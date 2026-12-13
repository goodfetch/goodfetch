//! Coherent WebGPU `GPUAdapterInfo` derivation from drawn WebGL `(vendor,
//! renderer)` strings and the browser's operating system.
//!
//! Pure string classification with zero runtime regex compilation, keeping
//! WebGL and WebGPU metadata aligned across Windows (`D3d12`), macOS
//! (`Metal`), Linux (`Vulkan`), and Android (`Vulkan`).

use crate::population::Os;
use crate::profile::{WebGpuAdapter, WebGpuBackend};

/// Derives coherent WebGPU adapter metadata from a WebGL `vendor`, WebGL
/// `renderer`, and operating system `os`.
pub(crate) fn derive(vendor: &str, renderer: &str, os: Os) -> WebGpuAdapter {
    let backend = match os {
        Os::Windows => WebGpuBackend::D3d12,
        Os::Macos => WebGpuBackend::Metal,
        Os::Linux | Os::Android => WebGpuBackend::Vulkan,
    };
    let lower_vendor = vendor.to_ascii_lowercase();
    let lower_renderer = renderer.to_ascii_lowercase();
    let (gpu_vendor, is_fallback_adapter) = classify_vendor(&lower_vendor, &lower_renderer);
    let description = clean_description(renderer);
    let device = extract_pci_device_id(renderer).unwrap_or_else(|| slugify(&description));
    let architecture = if is_fallback_adapter {
        String::new()
    } else {
        classify_architecture(gpu_vendor, &lower_renderer).to_owned()
    };

    WebGpuAdapter {
        vendor: gpu_vendor.to_owned(),
        architecture,
        device,
        description,
        backend,
        is_fallback_adapter,
    }
}

/// Maps WebGL vendor and renderer text to Dawn's normalized lower-case vendor
/// identifier and whether the adapter is a software fallback.
fn classify_vendor(lower_vendor: &str, lower_renderer: &str) -> (&'static str, bool) {
    if lower_renderer.contains("swiftshader") {
        return ("google", true);
    }
    if lower_renderer.contains("llvmpipe") {
        return ("mesa", true);
    }
    if lower_renderer.contains("microsoft basic render") {
        return ("microsoft", true);
    }
    if lower_renderer.contains("xclipse") || lower_vendor.contains("samsung") {
        return ("samsung", false);
    }
    if lower_renderer.contains("powervr") || lower_vendor.contains("imagination") {
        return ("img-tec", false);
    }
    if lower_renderer.contains("maleoon") || lower_vendor.contains("huawei") {
        return ("huawei", false);
    }
    if lower_vendor.contains("glenfly") || lower_renderer.contains("glenfly") {
        return ("glenfly", false);
    }
    if lower_vendor.contains("apple")
        || lower_renderer.contains("apple ")
        || lower_renderer.contains("agx ")
    {
        return ("apple", false);
    }
    if lower_vendor.contains("nvidia")
        || lower_renderer.contains("nvidia")
        || lower_renderer.contains("geforce")
        || lower_renderer.contains("quadro")
        || lower_renderer.contains("rtx ")
        || lower_renderer.contains("gtx ")
        || has_nouveau_code(lower_renderer)
    {
        return ("nvidia", false);
    }
    if lower_vendor.contains("amd")
        || lower_vendor.contains("ati ")
        || lower_renderer.contains("radeon")
        || lower_renderer.contains("amd ")
        || lower_renderer.contains("firepro")
    {
        return ("amd", false);
    }
    if lower_vendor.contains("intel") || lower_renderer.contains("intel") {
        return ("intel", false);
    }
    if lower_vendor.contains("qualcomm") || lower_renderer.contains("adreno") {
        return ("qualcomm", false);
    }
    if lower_vendor.contains("arm") || lower_renderer.contains("mali") {
        return ("arm", false);
    }
    ("google", true)
}

/// Recognizes Mesa Nouveau short GPU codes such as `NV117` or `NVD9`.
fn has_nouveau_code(lower_renderer: &str) -> bool {
    lower_renderer
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|token| {
            token.strip_prefix("nv").is_some_and(|rest| {
                (2..=3).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_hexdigit())
            })
        })
}

/// Classifies the GPU microarchitecture from the normalized vendor and lower-case
/// WebGL renderer text.
fn classify_architecture(gpu_vendor: &str, lower_renderer: &str) -> &'static str {
    match gpu_vendor {
        "apple" => "metal-3",
        "nvidia" => nvidia_architecture(lower_renderer),
        "amd" => amd_architecture(lower_renderer),
        "intel" => intel_architecture(lower_renderer),
        "arm" => arm_architecture(lower_renderer),
        "qualcomm" => qualcomm_architecture(lower_renderer),
        "samsung" => samsung_architecture(lower_renderer),
        "img-tec" => powervr_architecture(lower_renderer),
        "huawei" => "maleoon",
        "glenfly" => "arise",
        _ => "",
    }
}

fn nvidia_architecture(r: &str) -> &'static str {
    if contains_any(r, &["rtx 50", "rtx pro 5", "rtx pro 6", "b100", "b200"]) {
        "blackwell"
    } else if contains_any(r, &["rtx 40", "ada", "l40", "l4 "]) {
        "ada-lovelace"
    } else if contains_any(
        r,
        &["rtx 30", "rtx a", "a100", "a10", "a40", "mx550", "mx570"],
    ) {
        "ampere"
    } else if contains_any(
        r,
        &[
            "rtx 20",
            "gtx 16",
            "quadro rtx",
            "quadro t",
            "t400",
            "t600",
            "t1000",
            "t1200",
            "t2000",
            "mx450",
        ],
    ) {
        "turing"
    } else if contains_any(r, &["titan v", "gv100"]) {
        "volta"
    } else if contains_any(
        r,
        &[
            "gtx 10", "gt 10", "mx110", "mx130", "mx150", "mx230", "mx250", "mx330", "mx350",
            "quadro p", "p400", "p600", "p620", "p1000", "p2000", "p4000", "p5000", "titan x",
        ],
    ) {
        "pascal"
    } else if contains_any(
        r,
        &[
            "gtx 9", "gtx 8", "gtx 750", "gtx 745", "gt 9", "920m", "930m", "940m", "940mx",
            "quadro m", "nv11",
        ],
    ) {
        "maxwell"
    } else if contains_any(
        r,
        &[
            "gtx 6", "gtx 7", "gt 6", "gt 7", "quadro k", "k620", "k1200", "k2000", "k2200", "nvd",
            "nve",
        ],
    ) {
        "kepler"
    } else if contains_any(r, &["gtx 4", "gtx 5", "gt 4", "gt 5", "nvc"]) {
        "fermi"
    } else {
        "ampere"
    }
}

fn amd_architecture(r: &str) -> &'static str {
    if contains_any(r, &["rx 9", "gfx12"]) {
        "rdna-4"
    } else if contains_any(
        r,
        &[
            "rx 7", "740m", "760m", "780m", "840m", "860m", "880m", "890m", "phoenix", "krackan",
            "strix", "gfx11", "w7",
        ],
    ) {
        "rdna-3"
    } else if contains_any(
        r,
        &[
            "rx 6",
            "610m",
            "660m",
            "680m",
            "raphael",
            "rembrandt",
            "mendocino",
            "vangogh",
            "gfx103",
            "w6",
        ],
    ) {
        "rdna-2"
    } else if contains_any(
        r,
        &[
            "rx 53", "rx 55", "rx 56", "rx 57", "pro 53", "pro 55", "pro 56", "pro 57", "navi 1",
            "gfx101", "w5",
        ],
    ) {
        "rdna-1"
    } else if contains_any(
        r,
        &[
            "vega",
            "renoir",
            "cezanne",
            "barcelo",
            "lucienne",
            "picasso",
            "raven",
            "radeon vii",
            "radeon (tm) graphics",
            "radeon graphics",
        ],
    ) {
        "gcn-5"
    } else if contains_any(
        r,
        &[
            "rx 4", "rx 5", "pro 5", "pro wx", "polaris", "elle", "baffin",
        ],
    ) {
        "gcn-4"
    } else if contains_any(r, &["r9 3", "r7 3", "r5 3", "r9 m3", "fiji", "tonga"]) {
        "gcn-3"
    } else if contains_any(
        r,
        &[
            "r9 2", "r7 2", "r5 ", "r6 ", "r4 ", "r3 ", "r2 ", "hd 7", "hd 8",
        ],
    ) {
        "gcn-2"
    } else {
        "gcn-5"
    }
}

fn intel_architecture(r: &str) -> &'static str {
    if contains_any(r, &["(ptl", "panther lake"]) {
        "xe-3"
    } else if contains_any(
        r,
        &["arc(tm) b", "arc b", "140v", "130v", "(lnl", "lunar lake"],
    ) {
        "xe-2"
    } else if contains_any(
        r,
        &[
            "(mtl",
            "(arl",
            "meteor lake",
            "arrow lake",
            "arc(tm) graphics",
            "arc graphics",
        ],
    ) {
        "xe-lpg"
    } else if contains_any(r, &["arc(tm) a", "arc a", "(dg2", "alchemist"]) {
        "xe-hpg"
    } else if contains_any(
        r,
        &[
            "iris(r) xe",
            "iris xe",
            "uhd graphics 7",
            "(adl",
            "(rpl",
            "(tgl",
            "(rkl",
            "(dg1",
            "alder lake",
            "raptor lake",
            "tiger lake",
            "rocket lake",
            "xe graphics",
        ],
    ) {
        "xe-lp"
    } else if contains_any(
        r,
        &["(icl", "ice lake", "iris plus graphics g", "g7", "g4", "g1"],
    ) {
        "gen-11"
    } else if contains_any(
        r,
        &[
            "hd graphics 5",
            "hd graphics 6",
            "uhd graphics 6",
            "iris(tm) plus graphics",
            "iris plus graphics",
            "iris(tm) graphics 5",
            "iris(r) pro graphics 5",
            "(skl",
            "(kbl",
            "(cfl",
            "(whl",
            "(cml",
            "(glk",
            "(bxt",
            "(jsl",
            "(ehl",
        ],
    ) {
        "gen-9"
    } else if contains_any(
        r,
        &[
            "hd graphics 55",
            "hd graphics 56",
            "hd graphics 60",
            "iris(tm) graphics 6",
            "(bdw",
        ],
    ) {
        "gen-8"
    } else if contains_any(
        r,
        &["hd graphics 4", "hd graphics 2500", "(hsw", "(ivb", "(byt"],
    ) {
        "gen-7"
    } else if contains_any(r, &["hd graphics 2000", "hd graphics 3000", "(snb"]) {
        "gen-6"
    } else {
        "xe-lp"
    }
}

fn arm_architecture(r: &str) -> &'static str {
    if contains_any(r, &["g720", "g620", "g925", "g1-ultra", "g1 ultra"]) {
        "5th-gen"
    } else if contains_any(
        r,
        &[
            "g57",
            "g68",
            "g77",
            "g78",
            "g310",
            "g510",
            "g610",
            "g615",
            "g710",
            "g715",
            "immortalis",
        ],
    ) {
        "valhall"
    } else if contains_any(r, &["g31", "g51", "g52", "g71", "g72", "g76"]) {
        "bifrost"
    } else if contains_any(r, &["t6", "t7", "t8"]) {
        "midgard"
    } else {
        "valhall"
    }
}

fn qualcomm_architecture(r: &str) -> &'static str {
    if contains_any(r, &["adreno (tm) 8", "adreno 8", "x1-"]) {
        "adreno-8xx"
    } else if contains_any(r, &["adreno (tm) 7", "adreno 7"]) {
        "adreno-7xx"
    } else if contains_any(r, &["adreno (tm) 6", "adreno 6"]) {
        "adreno-6xx"
    } else if contains_any(r, &["adreno (tm) 5", "adreno 5"]) {
        "adreno-5xx"
    } else if contains_any(r, &["adreno (tm) 4", "adreno 4"]) {
        "adreno-4xx"
    } else if contains_any(r, &["adreno (tm) 3", "adreno 3"]) {
        "adreno-3xx"
    } else {
        "adreno-6xx"
    }
}

fn samsung_architecture(r: &str) -> &'static str {
    if contains_any(r, &["540", "550", "940", "950", "960"]) {
        "rdna-3"
    } else {
        "rdna-2"
    }
}

fn powervr_architecture(r: &str) -> &'static str {
    if contains_any(r, &["d-series", "dxt"]) {
        "d-series"
    } else if contains_any(r, &["c-series", "cxtp"]) {
        "c-series"
    } else if contains_any(r, &["b-series", "bxm"]) {
        "b-series"
    } else {
        "rogue"
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Extracts a hex PCI device ID such as `(0x0000747E)` as a normalized
/// lower-case hex string (`"0x747e"`).
fn extract_pci_device_id(renderer: &str) -> Option<String> {
    let mut rest = renderer;
    while let Some(pos) = rest.find("(0x").or_else(|| rest.find("(0X")) {
        let after = &rest[pos + 3..];
        if let Some(close) = after.find(')') {
            let digits = &after[..close];
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_hexdigit()) {
                let lower = digits.to_ascii_lowercase();
                let trimmed = lower.trim_start_matches('0');
                let normalized = if trimmed.is_empty() {
                    "0000".to_owned()
                } else if trimmed.len() < 4 {
                    format!("{trimmed:0>4}")
                } else {
                    trimmed.to_owned()
                };
                return Some(format!("0x{normalized}"));
            }
        }
        rest = &rest[pos + 3..];
    }
    None
}

/// Strips ANGLE, Direct3D, OpenGL, and Vulkan wrapper boilerplate from a WebGL
/// renderer string to yield a clean adapter description.
fn clean_description(renderer: &str) -> String {
    let mut text = renderer.trim().to_owned();

    // Unwrap outer `ANGLE (<vendor>, <device>, <api>)` layers (some Android
    // strings nest two ANGLE wrappers).
    for _ in 0..3 {
        let Some(inner) = unwrap_angle(&text) else {
            break;
        };
        text = inner;
    }

    // Strip Metal renderer prefix and Mesa prefixes.
    for prefix in ["ANGLE Metal Renderer: ", "Mesa DRI ", "Mesa "] {
        if let Some(stripped) = text.strip_prefix(prefix) {
            text = stripped.trim().to_owned();
        }
    }

    // Unwrap Vulkan wrapper such as `Vulkan 1.3.0 (SwiftShader Device ...)` or
    // `Imagination Technologies Vulkan 1.4.317 (PowerVR ...)`
    if let Some(vk_pos) = text.find("Vulkan ") {
        let after_vk = &text[vk_pos..];
        if let Some(open) = after_vk.find('(')
            && let Some(close) = matching_paren(after_vk, open)
        {
            text = after_vk[open + 1..close].trim().to_owned();
        }
    }

    // Strip Samsung Xclipse `((Samsung Xclipse 540) on Vulkan ...)` wrapper.
    if let Some((before, _)) = text.split_once(" on Vulkan") {
        text = before.trim().to_owned();
    }
    while text.starts_with('(')
        && text.ends_with(')')
        && matching_paren(&text, 0) == Some(text.len() - 1)
    {
        text = text[1..text.len() - 1].trim().to_owned();
    }

    // Strip Direct3D shader model, PCIe/SSE2, OpenGL Engine, and `, or similar`.
    for cut in [
        " Direct3D11",
        " Direct3D9",
        "/PCIe/SSE2",
        " OpenGL Engine",
        ", or similar",
    ] {
        if let Some((before, _)) = text.split_once(cut) {
            text = before.trim().to_owned();
        }
    }

    // Strip trailing `(0x...)` PCI device ID from the human-readable description.
    while let Some(pos) = text.find("(0x").or_else(|| text.find("(0X")) {
        if let Some(close) = text[pos..].find(')') {
            let mut next = String::with_capacity(text.len());
            next.push_str(text[..pos].trim_end());
            let tail = text[pos + close + 1..].trim_start();
            if !tail.is_empty() {
                if !next.is_empty() {
                    next.push(' ');
                }
                next.push_str(tail);
            }
            text = next;
        } else {
            break;
        }
    }

    // Collapse internal runs of whitespace.
    let collapsed: Vec<&str> = text.split_whitespace().collect();
    let cleaned = collapsed.join(" ");
    if cleaned.is_empty() {
        renderer.trim().to_owned()
    } else {
        cleaned
    }
}

/// Unwraps one `ANGLE (...)` envelope, dropping the leading vendor segment and
/// trailing API/driver segment when comma-separated at top-level depth.
fn unwrap_angle(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix("ANGLE (")?;
    let body = if let Some(close) = matching_paren(trimmed, 6) {
        &trimmed[7..close]
    } else {
        inner
    };
    let parts = split_top_level_commas(body);
    let chosen = match parts.as_slice() {
        [] => return None,
        [only] => only.trim(),
        [_, middle, ..] => middle.trim(),
    };
    Some(chosen.to_owned())
}

/// Finds the matching `)` for the `(` at byte offset `open`.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, byte) in text.as_bytes()[open..].iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits `text` on commas outside parentheses.
fn split_top_level_commas(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, byte) in text.bytes().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&text[start..]);
    parts
}

/// Converts a cleaned GPU description into a lower-case hyphen-separated device
/// token when no hex PCI device ID is present.
fn slugify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_dash = true;
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "generic".to_owned()
    } else {
        out
    }
}
