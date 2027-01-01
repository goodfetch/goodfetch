//! Layer 3 Spider (`spider 2.53.9`) competitor adapter speaking symmetric
//! `cold` (`--spec <in> --out <out>`) and `warm` (`--warm` NDJSON
//! `ready` -> `run` -> `done` -> `quit`) protocols (spec #4144, ticket #4175;
//! fairness fixes in #4730: bounded page delivery, a `/robots.txt`
//! fetch per discovered origin, and canonical `CHROME_BIN` version parity).

#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "standalone external competitor crate outside the Goodfetch workspace; workspace goodfetch-runtime/TaskTracker/Clock/sync wrappers are not dependencies"
)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufRead, Read as _, Seek as _, SeekFrom, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use spider::page::{Page, get_page_selectors};
use spider::reqwest::{Client, dns};
use spider::url::{Position, Url};
use spider::website::Website;
use tokio::sync::{OnceCell, mpsc};

#[cfg(feature = "jemalloc")]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChromeBinaryInfo {
    executable_path: String,
    version_string: String,
    numeric_version: Option<String>,
}

fn chrome_version_cache() -> &'static Mutex<BTreeMap<String, ChromeBinaryInfo>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, ChromeBinaryInfo>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn extract_chrome_numeric_version(version_text: &str) -> Option<String> {
    for token in version_text.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() == 4
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(token.to_owned());
        }
    }
    None
}

const PE_RT_VERSION: u32 = 16;
const PE_SUBDIR_FLAG: u32 = 0x8000_0000;
const PE_SUBDIR_MASK: u32 = 0x7FFF_FFFF;
const PE_MAX_SECTIONS: usize = 1024;
const PE_MAX_DIR_ENTRIES: usize = 4096;
const PE_MAX_VERSION_PROBES: usize = 64;
const PE_MAX_VERSION_RESOURCE: usize = 1_048_576;
const PE_VS_VERSION_MIN_BYTES: usize = 92;
const PE_VS_KEY_UTF16LE: [u8; 32] = *b"V\0S\0_\0V\0E\0R\0S\0I\0O\0N\0_\0I\0N\0F\0O\0\0\0";

struct PeVersionReader {
    file: File,
    file_len: u64,
    rsrc_base: u64,
    sections: Vec<[u32; 4]>, // [virtual_size, virtual_address, raw_size, raw_ptr]
}

impl PeVersionReader {
    fn open(path: &Path) -> Option<Self> {
        let mut file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();

        let mut dos = [0u8; 64];
        Self::read_at(&mut file, 0, &mut dos)?;
        if &dos[0..2] != b"MZ" {
            return None;
        }
        let pe_off = u64::from(u32::from_le_bytes(dos[0x3C..0x40].try_into().ok()?));

        let mut coff = [0u8; 24];
        Self::read_at(&mut file, pe_off, &mut coff)?;
        if &coff[0..4] != b"PE\0\0" {
            return None;
        }
        let sec_count = usize::from(u16::from_le_bytes(coff[6..8].try_into().ok()?));
        let opt_len = usize::from(u16::from_le_bytes(coff[20..22].try_into().ok()?));
        if sec_count == 0 || sec_count > PE_MAX_SECTIONS || !(120..=4096).contains(&opt_len) {
            return None;
        }

        let opt_off = pe_off.checked_add(24)?;
        let mut opt = vec![0u8; opt_len];
        Self::read_at(&mut file, opt_off, &mut opt)?;
        let (rva_cnt_off, dd_rsrc_off) = match u16::from_le_bytes(opt[0..2].try_into().ok()?) {
            0x010B => (92usize, 112usize),
            0x020B => (108usize, 128usize),
            _ => return None,
        };
        if opt.len() < dd_rsrc_off.checked_add(8)?
            || u32::from_le_bytes(opt.get(rva_cnt_off..rva_cnt_off + 4)?.try_into().ok()?) <= 2
        {
            return None;
        }
        let rsrc_rva = u32::from_le_bytes(opt.get(dd_rsrc_off..dd_rsrc_off + 4)?.try_into().ok()?);
        let rsrc_size =
            u32::from_le_bytes(opt.get(dd_rsrc_off + 4..dd_rsrc_off + 8)?.try_into().ok()?);
        if rsrc_rva == 0 || rsrc_size == 0 {
            return None;
        }

        let sec_off = opt_off.checked_add(u64::try_from(opt_len).ok()?)?;
        let mut sec_buf = vec![0u8; sec_count.checked_mul(40)?];
        Self::read_at(&mut file, sec_off, &mut sec_buf)?;
        let mut sections = Vec::with_capacity(sec_count);
        for hdr in sec_buf.as_chunks::<40>().0 {
            sections.push([
                u32::from_le_bytes(hdr[8..12].try_into().ok()?),
                u32::from_le_bytes(hdr[12..16].try_into().ok()?),
                u32::from_le_bytes(hdr[16..20].try_into().ok()?),
                u32::from_le_bytes(hdr[20..24].try_into().ok()?),
            ]);
        }
        let rsrc_base = Self::map_rva(&sections, rsrc_rva, 16)?;
        Some(Self {
            file,
            file_len,
            rsrc_base,
            sections,
        })
    }

    fn read_at(file: &mut File, offset: u64, dst: &mut [u8]) -> Option<()> {
        file.seek(SeekFrom::Start(offset)).ok()?;
        file.read_exact(dst).ok()
    }

    fn map_rva(sections: &[[u32; 4]], rva: u32, len: u32) -> Option<u64> {
        for &[vsize, vaddr, rsize, rptr] in sections {
            let span = vsize.max(rsize);
            let Some(rel) = rva.checked_sub(vaddr) else {
                continue;
            };
            if rel >= span {
                continue;
            }
            let end = rel.checked_add(len)?;
            if end > rsize {
                return None;
            }
            return u64::from(rptr).checked_add(u64::from(rel));
        }
        None
    }

    fn dir_entries(&mut self, rel: u32) -> Option<Vec<(bool, u32, u32)>> {
        let off = self.rsrc_base.checked_add(u64::from(rel))?;
        let mut hdr = [0u8; 16];
        Self::read_at(&mut self.file, off, &mut hdr)?;
        let named = usize::from(u16::from_le_bytes(hdr[12..14].try_into().ok()?));
        let ids = usize::from(u16::from_le_bytes(hdr[14..16].try_into().ok()?));
        let total = named.checked_add(ids)?;
        if total > PE_MAX_DIR_ENTRIES {
            return None;
        }
        let mut raw = vec![0u8; total.checked_mul(8)?];
        Self::read_at(&mut self.file, off.checked_add(16)?, &mut raw)?;
        let mut out = Vec::with_capacity(total);
        for (idx, chunk) in raw.as_chunks::<8>().0.iter().enumerate() {
            out.push((
                idx < named,
                u32::from_le_bytes(chunk[0..4].try_into().ok()?),
                u32::from_le_bytes(chunk[4..8].try_into().ok()?),
            ));
        }
        Some(out)
    }

    fn read_leaf_version(&mut self, data_entry_rel: u32) -> Option<String> {
        let entry_off = self.rsrc_base.checked_add(u64::from(data_entry_rel))?;
        let mut desc = [0u8; 16];
        Self::read_at(&mut self.file, entry_off, &mut desc)?;
        let data_rva = u32::from_le_bytes(desc[0..4].try_into().ok()?);
        let data_size_u32 = u32::from_le_bytes(desc[4..8].try_into().ok()?);
        let data_size = usize::try_from(data_size_u32).ok()?;
        if !(PE_VS_VERSION_MIN_BYTES..=PE_MAX_VERSION_RESOURCE).contains(&data_size) {
            return None;
        }
        let data_off = Self::map_rva(&self.sections, data_rva, data_size_u32)?;
        if data_off.checked_add(u64::from(data_size_u32))? > self.file_len {
            return None;
        }
        let mut vi = [0u8; PE_VS_VERSION_MIN_BYTES];
        Self::read_at(&mut self.file, data_off, &mut vi)?;
        let value_len = u16::from_le_bytes(vi[2..4].try_into().ok()?);
        if value_len < 52
            || vi[6..38] != PE_VS_KEY_UTF16LE
            || u32::from_le_bytes(vi[40..44].try_into().ok()?) != 0xFEEF_04BD
        {
            return None;
        }
        let file_ms = u32::from_le_bytes(vi[48..52].try_into().ok()?);
        let file_ls = u32::from_le_bytes(vi[52..56].try_into().ok()?);
        let prod_ms = u32::from_le_bytes(vi[56..60].try_into().ok()?);
        let prod_ls = u32::from_le_bytes(vi[60..64].try_into().ok()?);
        let (ms, ls) = if (file_ms | file_ls) != 0 {
            (file_ms, file_ls)
        } else if (prod_ms | prod_ls) != 0 {
            (prod_ms, prod_ls)
        } else {
            return None;
        };
        Some(format!(
            "{}.{}.{}.{}",
            ms >> 16,
            ms & 0xFFFF,
            ls >> 16,
            ls & 0xFFFF
        ))
    }

    fn read_version(&mut self) -> Option<String> {
        let level1 = self.dir_entries(0)?;
        let (_, _, ver_dir_off) = level1.into_iter().find(|&(is_named, id, off)| {
            !is_named && id == PE_RT_VERSION && (off & PE_SUBDIR_FLAG) != 0
        })?;
        let level2 = self.dir_entries(ver_dir_off & PE_SUBDIR_MASK)?;
        let mut l2_dirs = 0usize;
        let mut l3_entries = 0usize;
        for (_, _, id_off) in level2 {
            if (id_off & PE_SUBDIR_FLAG) == 0 {
                continue;
            }
            l2_dirs += 1;
            if l2_dirs > PE_MAX_VERSION_PROBES {
                return None;
            }
            let Some(level3) = self.dir_entries(id_off & PE_SUBDIR_MASK) else {
                continue;
            };
            for (_, _, lang_off) in level3 {
                l3_entries += 1;
                if l3_entries > PE_MAX_VERSION_PROBES {
                    return None;
                }
                if (lang_off & PE_SUBDIR_FLAG) != 0 {
                    continue;
                }
                if let Some(version) = self.read_leaf_version(lang_off) {
                    return Some(version);
                }
            }
        }
        None
    }
}

fn read_pe_version_from_rsrc(path: &Path) -> Option<String> {
    PeVersionReader::open(path)?.read_version()
}

fn probe_chrome_version(executable_path: &str) -> Result<ChromeBinaryInfo, String> {
    if let Ok(cache) = chrome_version_cache().lock()
        && let Some(cached) = cache.get(executable_path)
    {
        return Ok(cached.clone());
    }
    if let Some(pe_version) = read_pe_version_from_rsrc(Path::new(executable_path)) {
        let info = ChromeBinaryInfo {
            executable_path: executable_path.to_owned(),
            numeric_version: Some(pe_version.clone()),
            version_string: pe_version,
        };
        if let Ok(mut cache) = chrome_version_cache().lock() {
            cache.insert(executable_path.to_owned(), info.clone());
        }
        return Ok(info);
    }
    let mut cmd = Command::new(executable_path);
    cmd.arg("--version");
    #[cfg(windows)]
    let win_log_path = {
        let log_path = std::env::temp_dir().join(format!(
            "goodfetch-spider-chrome-ver-{}.log",
            std::process::id()
        ));
        cmd.env("CHROME_LOG_FILE", &log_path);
        log_path
    };
    let output_res = cmd.output();
    #[cfg(windows)]
    let _ = std::fs::remove_file(&win_log_path);
    let output = output_res.map_err(|err| {
        format!("failed to probe Chrome version via `{executable_path} --version`: {err}")
    })?;
    if !output.status.success() {
        return Err(format!(
            "`{executable_path} --version` exited with {}",
            output.status
        ));
    }
    let version_string = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if version_string.is_empty() {
        return Err(format!(
            "`{executable_path} --version` returned an empty version string"
        ));
    }
    let info = ChromeBinaryInfo {
        executable_path: executable_path.to_owned(),
        numeric_version: extract_chrome_numeric_version(&version_string),
        version_string,
    };
    if let Ok(mut cache) = chrome_version_cache().lock() {
        cache.insert(executable_path.to_owned(), info.clone());
    }
    Ok(info)
}

fn assert_chrome_version_matches(
    actual: &ChromeBinaryInfo,
    expected_raw: &str,
) -> Result<(), String> {
    let expected = expected_raw.trim();
    if expected.is_empty() {
        return Ok(());
    }
    let expected_numeric = extract_chrome_numeric_version(expected);
    let matches_full = actual.version_string == expected;
    let matches_numeric = expected_numeric
        .as_deref()
        .zip(actual.numeric_version.as_deref())
        .is_some_and(|(exp_num, act_num)| {
            (expected == exp_num || actual.version_string == act_num) && act_num == exp_num
        });
    if !matches_full && !matches_numeric {
        return Err(format!(
            "CHROME_BIN version mismatch for `{}`: expected `{expected}`, got `{}`",
            actual.executable_path, actual.version_string
        ));
    }
    Ok(())
}

fn resolve_canonical_chrome_with(
    chrome_bin: Option<&str>,
    expected_version: Option<&str>,
) -> Result<ChromeBinaryInfo, String> {
    let env_bin = chrome_bin.map(str::trim).unwrap_or("");
    if env_bin.is_empty() {
        return Err(
            "no canonical Chromium binary available for Spider chrome mode (set CHROME_BIN)"
                .to_owned(),
        );
    }
    if !Path::new(env_bin).is_file() {
        return Err(format!("injected CHROME_BIN does not exist: {env_bin}"));
    }
    let info = probe_chrome_version(env_bin)?;
    if let Some(expected) = expected_version {
        assert_chrome_version_matches(&info, expected)?;
    }
    Ok(info)
}

fn resolve_canonical_chrome(expected_from_spec: Option<&str>) -> Result<ChromeBinaryInfo, String> {
    let env_bin = std::env::var("CHROME_BIN").ok();
    let expected_env = std::env::var("GOODFETCH_EXPECTED_CHROME_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("EXPECTED_CHROME_VERSION")
                .ok()
                .filter(|v| !v.trim().is_empty())
        });
    let expected = expected_from_spec
        .filter(|v| !v.trim().is_empty())
        .map(str::to_owned)
        .or(expected_env);
    resolve_canonical_chrome_with(env_bin.as_deref(), expected.as_deref())
}

fn subscribe_capacity(concurrency: u32) -> usize {
    let workers = usize::try_from(concurrency.max(1)).unwrap_or(4);
    // Scheduled crawls can buffer two waves before sending must wait.
    workers.saturating_mul(2).clamp(16, 512)
}

struct TrialSpec {
    scenario: String,
    seed_url: String,
    proving_ground_addr: SocketAddr,
    expected_pages: u64,
    concurrency: u32,
    timeout: Duration,
    respect_robots: bool,
    render_js: bool,
    expected_chrome_version: Option<String>,
}

const RETRY_LIMIT: u8 = 0;

impl TrialSpec {
    fn scheduled(&self) -> bool {
        self.respect_robots || self.scenario == "handled"
    }

    fn worker_limit(&self) -> usize {
        usize::try_from(self.concurrency.max(1)).unwrap_or(4)
    }

    fn website_page_budget(&self) -> u32 {
        u32::try_from(self.expected_pages.max(1)).unwrap_or(u32::MAX)
    }

    fn scheduled_page_budget(&self) -> usize {
        usize::try_from(self.expected_pages.max(1)).unwrap_or(usize::MAX)
    }

    fn from_value(v: &Value) -> Result<Self, String> {
        let scenario = v
            .get("scenario")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing `scenario`".to_owned())?
            .to_owned();
        let seed_url = v
            .get("seed_url")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing `seed_url`".to_owned())?
            .to_owned();
        let expected_pages = v.get("expected_pages").and_then(Value::as_u64).unwrap_or(1);
        let concurrency = v
            .get("concurrency")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(4);
        let respect_robots = v
            .get("respect_robots")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let render_js = v.get("render_js").and_then(Value::as_bool).unwrap_or(false);
        let expected_chrome_version = v
            .get("extra")
            .and_then(|e| e.get("expected_chrome_version"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(Self {
            scenario,
            seed_url,
            proving_ground_addr: v
                .get("proving_ground_addr")
                .and_then(Value::as_str)
                .ok_or("missing `proving_ground_addr`")?
                .parse()
                .map_err(|_| "invalid `proving_ground_addr`")?,
            expected_pages,
            concurrency,
            timeout: Duration::from_millis(
                v.get("timeout_ms")
                    .and_then(Value::as_u64)
                    .filter(|ms| *ms > 0)
                    .unwrap_or(30_000),
            ),
            respect_robots,
            render_js,
            expected_chrome_version,
        })
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--warm") {
        emit_line(&json!({
            "type": "ready",
            "protocol": 1,
            "pid": std::process::id(),
        }));

        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(raw) = line else { break };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match msg.get("type").and_then(Value::as_str) {
                Some("quit") => break,
                Some("run") => {
                    let id = msg
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let result = match msg
                        .get("spec")
                        .ok_or_else(|| "missing `spec`".to_owned())
                        .and_then(TrialSpec::from_value)
                    {
                        Ok(spec) => run_spider_trial(&spec).await,
                        Err(err) => setup_error(
                            &err,
                            0.0,
                            msg["spec"]["scenario"].as_str().unwrap_or_default(),
                            msg["spec"]["render_js"].as_bool().unwrap_or(false),
                        ),
                    };
                    emit_line(&json!({
                        "type": "done",
                        "id": id,
                        "result": result,
                    }));
                }
                _ => {}
            }
        }
        return;
    }

    let spec_path = arg_value(&args, "--spec").map(PathBuf::from);
    let out_path = arg_value(&args, "--out").map(PathBuf::from);
    let (Some(spec_path), Some(out_path)) = (spec_path, out_path) else {
        eprintln!("usage: goodfetch-compare-spider --spec <in.json> --out <out.json> | --warm");
        std::process::exit(2);
    };
    let raw = std::fs::read_to_string(&spec_path).unwrap_or_else(|e| {
        eprintln!("failed reading spec: {e}");
        std::process::exit(1);
    });
    let val: Value = serde_json::from_str(&raw).unwrap_or_else(|e| {
        eprintln!("failed parsing spec JSON: {e}");
        std::process::exit(1);
    });
    let spec = TrialSpec::from_value(&val).unwrap_or_else(|e| {
        eprintln!("invalid spec: {e}");
        std::process::exit(1);
    });
    let output = run_spider_trial(&spec).await;
    let encoded = serde_json::to_string_pretty(&output).unwrap_or_else(|e| {
        eprintln!("failed serializing output: {e}");
        std::process::exit(1);
    });
    if let Err(e) = std::fs::write(&out_path, encoded) {
        eprintln!("failed writing output: {e}");
        std::process::exit(1);
    }
}

#[derive(Default)]
struct Delivery {
    items: Vec<Value>,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
    handler_calls: Option<u64>,
    error: Option<String>,
}

impl Delivery {
    fn record(&mut self, item: Result<Value, String>, started: Instant) {
        match item {
            Ok(item) => {
                self.items.push(item);
                let now_ms = started.elapsed().as_secs_f64() * 1000.0;
                self.first_result_ms.get_or_insert(now_ms);
                self.last_consumed_ms = Some(now_ms);
            }
            Err(err) => {
                self.error.get_or_insert(err);
            }
        }
    }
}

fn page_item(
    page: &Page,
    handler_calls: Option<&mut u64>,
    is_rendered: bool,
) -> Result<Value, String> {
    let status = page.status_code.as_u16();
    let url = page.get_url_final();
    // Spider maps some transport failures to a synthetic 400. A genuine
    // HTTP error still comes with a response header map.
    if page.headers.is_none() && page.error_status.is_some() {
        return Err(format!(
            "Spider did not receive an HTTP response from {url}"
        ));
    }
    let bytes = page.size();
    if let Some(count) = handler_calls {
        *count += 1;
        if status == 200 {
            let fields = extract_handled_fields(page.get_html_bytes_u8(), url)?;
            let title = fields.get("title").and_then(Value::as_str);
            return Ok(json!({
                "url": url,
                "status": status,
                "title": title,
                "format": "fields",
                "fields": fields,
                "bytes": bytes,
            }));
        }
    }
    if status == 200 && is_rendered {
        let html = page.get_html_bytes_u8();
        let script_marker = extract_rendered_script_marker(html);
        let observed_viewport = extract_rendered_viewport(html);
        let sandbox_disabled = std::env::var("CHROME_ARGS")
            .ok()
            .is_some_and(|args| args.split_whitespace().any(|a| a == "--no-sandbox"));
        let mut rendered_page = serde_json::Map::new();
        rendered_page.insert("account".to_owned(), json!("public"));
        if let Some((width, height)) = observed_viewport {
            rendered_page.insert(
                "viewport".to_owned(),
                json!({ "width": width, "height": height }),
            );
        }
        rendered_page.insert(
            "sandbox".to_owned(),
            json!({ "state": if sandbox_disabled { "disabled" } else { "full" } }),
        );
        return Ok(json!({
            "url": url,
            "status": status,
            "script_marker": script_marker,
            "rendered_page": Value::Object(rendered_page),
            "bytes": bytes,
        }));
    }
    if status == 200 || ((400..500).contains(&status) && status != 429) {
        Ok(json!({ "url": url, "status": status, "bytes": bytes }))
    } else {
        Err(format!(
            "Spider request to {url} failed with status {status}"
        ))
    }
}

async fn crawl_website(
    mut website: Website,
    is_rendered: bool,
    started: Instant,
) -> Result<Delivery, String> {
    let delivery = Arc::new(Mutex::new(Delivery::default()));
    let collector = Arc::clone(&delivery);
    // Spider calls this hook with each completed page before its lossy
    // broadcast. Always accept the links, including on a delivery error.
    // Only the finished record and its timestamp need synchronization.
    website.with_on_should_crawl_callback_closure(Some(move |page: &Page| {
        let item = page_item(page, None, is_rendered);
        if let Ok(mut records) = collector.lock() {
            records.record(item, started);
        }
        true
    }));

    #[cfg(feature = "chrome")]
    if is_rendered {
        website.crawl().await;
    } else {
        website.crawl_raw().await;
    }
    #[cfg(not(feature = "chrome"))]
    website.crawl_raw().await;
    drop(website);
    // Fail on a live callback or poisoned collector even if the buffered
    // rows look complete.
    Arc::try_unwrap(delivery)
        .map_err(|_| "Spider page callback outlived the crawl")?
        .into_inner()
        .map_err(|_| "Spider page collector panicked".to_owned())
}

async fn crawl_scheduled(
    mut website: Website,
    spec: &TrialSpec,
    started: Instant,
    attempts: &Arc<AtomicU64>,
) -> Result<Delivery, String> {
    let (sender, mut pages) = mpsc::channel(subscribe_capacity(spec.concurrency));
    let is_handled = spec.scenario == "handled";
    let is_rendered = spec.render_js;
    let reading = tokio::spawn(async move {
        let mut delivery = Delivery {
            handler_calls: is_handled.then_some(0),
            ..Delivery::default()
        };
        while let Some(page) = pages.recv().await {
            let item = page_item(&page, delivery.handler_calls.as_mut(), is_rendered);
            delivery.record(item, started);
            if delivery.error.is_some() {
                break;
            }
        }
        delivery
    });
    let (client, _control) = website.setup_base();
    let crawl_result = crawl_pages(spec, sender, client, attempts).await;
    let mut delivery = reading
        .await
        .map_err(|err| format!("collector task failed: {err}"))?;
    if let Err(err) = crawl_result {
        delivery.error.get_or_insert(err);
    }
    Ok(delivery)
}

fn is_http_trial(scenario: &str, render_js: bool) -> bool {
    !render_js
        && matches!(
            scenario,
            "raw" | "realistic" | "handled" | "polite" | "extraction"
        )
}

fn setup_error(message: &str, elapsed_ms: f64, scenario: &str, render_js: bool) -> Value {
    let mut output = error_output(message, elapsed_ms);
    if is_http_trial(scenario, render_js) {
        output["http_client"] = http_client(None, Some(0));
    }
    output
}

fn http_client(applied: Option<&TrialSpec>, page_attempts: Option<u64>) -> Value {
    // In 2.53.9 the balance feature may replace Website's semaphore under
    // load. Direct runs can omit the opt-in that the manifest sets.
    let worker_limit = applied
        .filter(|spec| {
            spec.scheduled()
                || std::env::var("SPIDER_RESPECT_CONCURRENCY_UNDER_LOAD")
                    .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        })
        .map(TrialSpec::worker_limit);
    let page_budget = applied.map(|spec| {
        if spec.scheduled() {
            spec.scheduled_page_budget()
        } else {
            spec.website_page_budget() as usize
        }
    });
    json!({
        "page_attempts": page_attempts,
        // Both paths stop scheduling at the cap, without a refusal hook.
        "budget_rejections": null,
        "settings": {
            "worker_limit": worker_limit,
            "page_budget": page_budget,
            "request_timeout_ms": applied.map(|spec| spec.timeout.as_millis()),
            "retry_limit": applied.map(|_| RETRY_LIMIT),
            // reqwest's retry policy does not bound cancelled pool checkouts in hyper-util.
            "transport_retry_limit": null,
            "client_scope": applied.map(|_| "job"),
            "policy_scope": applied.map(|spec| if spec.respect_robots { "job" } else { "disabled" }),
            "document_cache": applied.map(|_| "bypassed"),
        },
    })
}

async fn run_spider_trial(spec: &TrialSpec) -> Value {
    let started = Instant::now();
    if spec.render_js {
        if let Err(err) = resolve_canonical_chrome(spec.expected_chrome_version.as_deref()) {
            return error_output(&err, started.elapsed().as_secs_f64() * 1000.0);
        }
        #[cfg(not(feature = "chrome"))]
        {
            return error_output(
                "Spider chrome mode requires building with `--features chrome`",
                started.elapsed().as_secs_f64() * 1000.0,
            );
        }
    }

    let mut website = Website::new(&spec.seed_url);
    website
        .with_respect_robots_txt(false)
        .with_retry(RETRY_LIMIT)
        .with_request_timeout(Some(spec.timeout))
        .with_subdomains(spec.scenario == "polite")
        .with_limit(spec.website_page_budget())
        .with_concurrency_limit(Some(spec.worker_limit()));
    // The pinned HTTP build omits cache_request. ETag storage is opt-in.
    website.configuration.with_etag_cache(false);

    let client =
        match build_local_redirect_client(&mut website, &spec.seed_url, spec.proving_ground_addr) {
            Ok(client) => client,
            Err(err) => {
                return setup_error(
                    &err,
                    started.elapsed().as_secs_f64() * 1000.0,
                    &spec.scenario,
                    spec.render_js,
                );
            }
        };
    website.set_http_client(client);

    // Website's link callback runs after the seed fetch. Only the Page
    // scheduler exposes a pre-dispatch hook for every page.
    let (result, attempts) = if spec.scheduled() {
        let attempts = Arc::default();
        let result = crawl_scheduled(website, spec, started, &attempts).await;
        (result, Some(attempts.load(Ordering::Relaxed)))
    } else {
        (crawl_website(website, spec.render_js, started).await, None)
    };
    let close_completed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut output = delivery_output(result, spec, close_completed_ms);
    if is_http_trial(&spec.scenario, spec.render_js) {
        output["http_client"] = http_client(Some(spec), attempts);
    }
    output
}

fn delivery_output(
    result: Result<Delivery, String>,
    spec: &TrialSpec,
    close_completed_ms: f64,
) -> Value {
    let Delivery {
        items,
        first_result_ms,
        last_consumed_ms,
        handler_calls,
        error,
    } = match result {
        Ok(delivery) => delivery,
        Err(err) => return error_output(&err, close_completed_ms),
    };
    if let Some(err) = error {
        let mut output = error_output(&err, close_completed_ms);
        if let Some(count) = handler_calls {
            output["handler_calls"] = json!(count);
        }
        return output;
    }

    let target = spec.expected_pages.max(1);
    let fetched = items.len() as u64;
    let steady_rate_per_sec =
        compute_steady_rate_per_sec(fetched, first_result_ms, last_consumed_ms);
    let ok = fetched >= target;
    let error = if ok {
        Value::Null
    } else {
        Value::String(format!("Spider fetched {fetched}/{target} pages"))
    };

    let mut output = json!({
        "ok": ok,
        "error": error,
        "pages_fetched": fetched,
        "items": items,
        "browser_launched": spec.render_js,
        "elapsed_ms": close_completed_ms,
        "delivery_timing": {
            "first_result_ms": first_result_ms,
            "last_consumed_ms": last_consumed_ms,
            "close_completed_ms": close_completed_ms,
            "steady_rate_per_sec": steady_rate_per_sec,
        },
    });
    if let Some(count) = handler_calls {
        output["handler_calls"] = json!(count);
    }
    output
}

fn compute_steady_rate_per_sec(
    fetched: u64,
    first_result_ms: Option<f64>,
    last_consumed_ms: Option<f64>,
) -> Option<f64> {
    if fetched < 2 {
        return None;
    }
    let first = first_result_ms?;
    let last = last_consumed_ms?;
    if !first.is_finite() || !last.is_finite() || first < 0.0 || last <= first {
        return None;
    }
    Some(((fetched - 1) as f64) / ((last - first) / 1000.0))
}

fn extract_rendered_script_marker(html: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(html).ok()?;
    let needle = "data-rendered-marker=\"";
    let start = text.find(needle)? + needle.len();
    let rest = text.get(start..)?;
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_rendered_viewport(html: &[u8]) -> Option<(u32, u32)> {
    let text = std::str::from_utf8(html).ok()?;
    let needle = "data-rendered-viewport=\"";
    let start = text.find(needle)? + needle.len();
    let rest = text.get(start..)?;
    let end = rest.find('"')?;
    let (w_str, h_str) = rest[..end].split_once('x')?;
    let width: u32 = w_str.trim().parse().ok()?;
    let height: u32 = h_str.trim().parse().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

#[cfg(feature = "handled")]
const HANDLED_FIELDS: [(&str, &str, Option<&str>); 20] = [
    ("title", "title", None),
    ("name", "article.item > h1.name", None),
    ("id", "article.item", Some("data-id")),
    ("home", "nav > a", Some("href")),
    ("home_label", "nav > a", None),
    ("header", "header > p", None),
    ("nav", "nav > p", None),
    ("footer", "footer > p", None),
    (
        "first_child",
        "ul.pages > li:nth-child(1) > a",
        Some("href"),
    ),
    ("first_child_name", "ul.pages > li:nth-child(1) > a", None),
    (
        "second_child",
        "ul.pages > li:nth-child(2) > a",
        Some("href"),
    ),
    ("second_child_name", "ul.pages > li:nth-child(2) > a", None),
    ("paragraph_1", "article.item > p:nth-of-type(1)", None),
    ("paragraph_2", "article.item > p:nth-of-type(2)", None),
    ("paragraph_3", "article.item > p:nth-of-type(3)", None),
    ("paragraph_4", "article.item > p:nth-of-type(4)", None),
    ("paragraph_5", "article.item > p:nth-of-type(5)", None),
    ("paragraph_6", "article.item > p:nth-of-type(6)", None),
    ("paragraph_7", "article.item > p:nth-of-type(7)", None),
    ("paragraph_8", "article.item > p:nth-of-type(8)", None),
];

#[cfg(feature = "handled")]
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

#[cfg(feature = "handled")]
fn handled_selectors() -> Result<&'static [lol_html::Selector], String> {
    use std::sync::OnceLock;

    static CACHED: OnceLock<Result<Vec<lol_html::Selector>, String>> = OnceLock::new();
    let cached = CACHED.get_or_init(|| {
        HANDLED_FIELDS
            .iter()
            .map(|(_, selector_str, _)| {
                selector_str
                    .parse::<lol_html::Selector>()
                    .map_err(|err| format!("parsing selector `{selector_str}`: {err}"))
            })
            .collect()
    });
    match cached {
        Ok(selectors) => Ok(selectors.as_slice()),
        Err(err) => Err(err.clone()),
    }
}

#[cfg(feature = "handled")]
fn extract_handled_fields(
    html: &[u8],
    url: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    use std::cell::RefCell;

    use lol_html::{ElementContentHandlers, HtmlRewriter, Settings};

    #[derive(Default)]
    struct FieldState {
        value: Option<String>,
        reading: bool,
    }
    let selectors = handled_selectors()?;
    let states: RefCell<Vec<FieldState>> = RefCell::new(
        HANDLED_FIELDS
            .iter()
            .map(|_| FieldState::default())
            .collect(),
    );
    let mut handlers = Vec::with_capacity(HANDLED_FIELDS.len());
    for (index, (_, _, attribute)) in HANDLED_FIELDS.iter().enumerate() {
        let states_ref = &states;
        let on_element = move |el: &mut lol_html::html_content::Element<'_, '_>| {
            let field = &mut states_ref.borrow_mut()[index];
            field.reading = field.value.is_none();
            if field.reading {
                field.value = match attribute {
                    Some(name) => el.get_attribute(name),
                    None => Some(String::new()),
                };
                field.reading = attribute.is_none();
            }
            Ok(())
        };
        let handler = ElementContentHandlers::default().element(on_element);
        let handler = if attribute.is_none() {
            handler.text(move |chunk: &mut lol_html::html_content::TextChunk<'_>| {
                let field = &mut states_ref.borrow_mut()[index];
                if field.reading
                    && let Some(value) = field.value.as_mut()
                {
                    value.push_str(chunk.as_str());
                }
                Ok(())
            })
        } else {
            handler
        };
        handlers.push((std::borrow::Cow::Borrowed(&selectors[index]), handler));
    }
    let mut rewriter = HtmlRewriter::new(
        Settings {
            element_content_handlers: handlers,
            ..Settings::new()
        },
        |_: &[u8]| {},
    );
    let map_err = |err: lol_html::errors::RewritingError| format!("parsing {url}: {err}");
    rewriter.write(html).map_err(map_err)?;
    rewriter.end().map_err(map_err)?;
    let mut out = serde_json::Map::with_capacity(HANDLED_FIELDS.len());
    for ((name, _, _), field) in HANDLED_FIELDS.iter().zip(states.into_inner()) {
        let value = field
            .value
            .map(|raw| collapse_whitespace(&html_escape::decode_html_entities(&raw)));
        out.insert((*name).to_owned(), value.into());
    }
    Ok(out)
}

#[cfg(not(feature = "handled"))]
fn extract_handled_fields(
    _html: &[u8],
    _url: &str,
) -> Result<serde_json::Map<String, Value>, String> {
    Err("Spider handled scenario requires building with `--features handled`".to_owned())
}

// Spider 2.53.9's Website uses one robots parser for all origins. It can
// also terminate on a leaf while sibling links remain in the current stream.
// For policy checks and article handlers, keep a bounded queue in front
// of Spider's HTTP client, Page and link extraction.
async fn crawl_pages(
    spec: &TrialSpec,
    sender: mpsc::Sender<Page>,
    client: Client,
    attempts: &Arc<AtomicU64>,
) -> Result<(), String> {
    let seed = Url::parse(&spec.seed_url).map_err(|e| e.to_string())?;
    let mut pending = VecDeque::from([seed.clone()]);
    let mut queued = HashSet::from([seed.clone()]);
    let mut policies = HashMap::new();
    let mut jobs = tokio::task::JoinSet::new();
    let limit = spec.worker_limit();
    let mut remaining = spec.scheduled_page_budget();
    let external = Arc::new(
        [spider::CaseInsensitiveString::from("*")]
            .into_iter()
            .collect(),
    );
    let failure = loop {
        while jobs.len() < limit.min(remaining)
            && let Some(url) = pending.pop_front()
        {
            let policy = spec.respect_robots.then(|| {
                Arc::clone(
                    policies
                        .entry(url.origin())
                        .or_insert_with(|| Arc::new(OnceCell::new())),
                )
            });
            let client = client.clone();
            let external = Arc::clone(&external);
            let attempts = Arc::clone(attempts);
            jobs.spawn(async move {
                if let Some(policy) = policy {
                    let rules = policy
                        .get_or_init(|| fetch_robots_disallows(&client, &url))
                        .await;
                    let rules = rules.as_ref().map_err(Clone::clone)?;
                    if !rules.allows(&url[Position::BeforePath..Position::AfterQuery]) {
                        return Ok::<_, String>(None);
                    }
                }
                attempts.fetch_add(1, Ordering::Relaxed);
                let mut page = Page::new_page(url.as_str(), &client).await;
                page.set_external(external);
                let final_url = Url::parse(page.get_url_final()).map_err(|e| e.to_string())?;
                let selectors = get_page_selectors(final_url.as_str(), false, false);
                let links = page.links(&selectors, &Some(Box::new(final_url))).await;
                Ok(Some((page, links)))
            });
        }
        let Some(result) = jobs.join_next().await else {
            return Ok(());
        };
        let (page, links) = match result {
            Ok(Ok(Some(page))) => page,
            Ok(Ok(None)) => continue,
            Ok(Err(err)) => break err,
            Err(err) => break err.to_string(),
        };
        if sender.send(page).await.is_err() {
            break "Spider page stream closed".to_owned();
        }
        remaining -= 1;
        for link in links {
            let Ok(mut next) = Url::parse(&link) else {
                continue;
            };
            next.set_fragment(None);
            let host_ok = if spec.scenario == "polite" {
                next.host_str().is_some_and(is_localhost_domain)
            } else {
                next.host_str() == seed.host_str()
            };
            if host_ok
                && next.scheme() == seed.scheme()
                && next.port_or_known_default() == seed.port_or_known_default()
                && queued.insert(next.clone())
            {
                pending.push_back(next);
            }
        }
    };
    // Dropping a JoinSet requests cancellation but does not wait for it.
    // Finish cancellation before reporting the last admitted dispatch.
    jobs.shutdown().await;
    Err(failure)
}

async fn fetch_robots_disallows(client: &Client, url: &Url) -> Result<RobotsRules, String> {
    let robots_url = url.join("/robots.txt").map_err(|e| e.to_string())?;
    let response = client
        .get(robots_url.clone())
        .send()
        .await
        .map_err(|e| format!("robots.txt request failed: {e:?}"))?;
    let status = response.status();
    if status.is_client_error() && status.as_u16() != 429 {
        return Ok(RobotsRules::default());
    }
    if !status.is_success() {
        return Err(format!("{robots_url} returned HTTP {status}"));
    }
    let body = response.text().await.map_err(|e| e.to_string())?;
    Ok(RobotsRules::parse(&body))
}

// The Proving ground publishes rules for the wildcard agent. Match the
// actual discovered path, including wildcards in the middle of a rule.
#[derive(Default)]
struct RobotsRules(Vec<(String, bool)>);

impl RobotsRules {
    fn parse(body: &str) -> Self {
        let mut rules = Self::default();
        let mut applies = false;
        let mut saw_rule = false;
        for line in body.lines() {
            let Some((key, value)) = line.split('#').next().unwrap_or("").split_once(':') else {
                continue;
            };
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "user-agent" => {
                    applies = (!saw_rule && applies) || value == "*";
                    saw_rule = false;
                }
                key @ ("allow" | "disallow") => {
                    saw_rule = true;
                    if applies && !value.is_empty() {
                        rules.0.push((value.to_owned(), key == "allow"));
                    }
                }
                _ => {}
            }
        }
        rules
    }

    fn allows(&self, path: &str) -> bool {
        self.0
            .iter()
            .filter(|(pattern, _)| matches_robots_pattern(pattern, path))
            .max_by_key(|(pattern, allow)| (pattern.len(), *allow))
            .is_none_or(|(_, allow)| *allow)
    }
}

fn matches_robots_pattern(pattern: &str, path: &str) -> bool {
    let anchored = pattern.ends_with('$');
    let pattern = pattern.strip_suffix('$').unwrap_or(pattern);
    let Some((prefix, wildcards)) = pattern.split_once('*') else {
        return if anchored {
            path == pattern
        } else {
            path.starts_with(pattern)
        };
    };
    let Some(mut tail) = path.strip_prefix(prefix) else {
        return false;
    };
    let mut parts = wildcards.split('*').peekable();
    while let Some(part) = parts.next() {
        if anchored && parts.peek().is_none() {
            return tail.ends_with(part);
        }
        let Some((_, rest)) = tail.split_once(part) else {
            return false;
        };
        tail = rest;
    }
    true
}

struct LocalhostResolver(SocketAddr);

impl dns::Resolve for LocalhostResolver {
    fn resolve(&self, name: dns::Name) -> dns::Resolving {
        let addr = self.0;
        Box::pin(async move {
            if !is_localhost_domain(name.as_str()) {
                return Err("name outside the Proving ground".into());
            }
            Ok(Box::new(std::iter::once(addr)) as dns::Addrs)
        })
    }
}

fn is_localhost_domain(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
}

fn is_local_proving_ground_host(host: &str) -> bool {
    if is_localhost_domain(host) {
        return true;
    }
    let ip_host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    ip_host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

/// Spider 2.53.9's built-in redirect policies unconditionally reject loopback
/// and `*.localhost` redirect targets as SSRF even when the seed URL itself is
/// on the local Proving ground. When crawling a local Proving ground host,
/// allow redirects within the seed's local host/namespace up to 10 hops while
/// keeping Spider's standard HTTP client builder settings, and map `*.localhost`
/// directly to the trial's socket address, including a shaped network peer.
fn build_local_redirect_client(
    website: &mut Website,
    seed_url: &str,
    address: SocketAddr,
) -> Result<Client, String> {
    let parsed = Url::parse(seed_url).map_err(|e| e.to_string())?;
    if parsed.port_or_known_default() != Some(address.port()) {
        return Err("seed port differs from the Proving ground address".to_owned());
    }
    let seed_host = parsed.host_str().ok_or("seed URL missing host")?.to_owned();
    if !is_local_proving_ground_host(&seed_host) {
        return Err("seed URL outside the Proving ground".to_owned());
    }
    let allow_localhost_subdomains = is_localhost_domain(&seed_host);
    let policy = spider::reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("too many redirects");
        }
        let target_url = attempt.url();
        let scheme = target_url.scheme();
        if scheme != "http" && scheme != "https" {
            return attempt.error("redirect to non-HTTP scheme");
        }
        if attempt
            .previous()
            .last()
            .is_some_and(|last| last.origin() == target_url.origin())
        {
            attempt.follow()
        } else {
            attempt.error("redirect left local Proving ground host")
        }
    });
    website.configure_headers();
    let mut builder = website
        .configure_http_client_builder()
        .no_proxy()
        .retry(spider::reqwest::retry::never())
        .redirect(policy);
    if allow_localhost_subdomains {
        builder = builder.dns_resolver(Arc::new(LocalhostResolver(address)));
    }
    builder.build().map_err(|e| e.to_string())
}

fn error_output(msg: &str, elapsed_ms: f64) -> Value {
    json!({
        "ok": false,
        "error": msg,
        "pages_fetched": 0,
        "items": [],
        "browser_launched": false,
        "elapsed_ms": elapsed_ms,
    })
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn emit_line(val: &Value) {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = writeln!(lock, "{val}");
    let _ = lock.flush();
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    use super::*;

    struct TestServer {
        port: u16,
        robots_fetches: Arc<AtomicUsize>,
        disallowed_fetches: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start() -> Self {
            Self::listen("127.0.0.1:0")
        }

        fn listen(address: &str) -> Self {
            let listener = TcpListener::bind(address).expect("bind loopback");
            let port = listener.local_addr().expect("local addr").port();
            listener.set_nonblocking(true).expect("nonblocking");
            let robots_fetches = Arc::new(AtomicUsize::new(0));
            let disallowed_fetches = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));

            let r_count = Arc::clone(&robots_fetches);
            let d_count = Arc::clone(&disallowed_fetches);
            let stop_flag = Arc::clone(&stop);

            let handle = std::thread::spawn(move || {
                while !stop_flag.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let mut buf = [0u8; 4096];
                            let n = stream.read(&mut buf).unwrap_or(0);
                            if n == 0 {
                                continue;
                            }
                            let req = String::from_utf8_lossy(&buf[..n]);
                            let second_origin =
                                req.to_ascii_lowercase().contains("host: two.localhost:");
                            let path = req
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/");
                            let (status, content_type, body) = match path {
                                "/robots.txt" if req.to_ascii_lowercase().contains("host: busy.localhost:") => {
                                    r_count.fetch_add(1, Ordering::SeqCst);
                                    ("429 Too Many Requests", "text/plain", String::new())
                                }
                                "/robots.txt" if req.to_ascii_lowercase().contains("host: down.localhost:") => {
                                    r_count.fetch_add(1, Ordering::SeqCst);
                                    ("503 Service Unavailable", "text/plain", String::new())
                                }
                                "/robots.txt" if req.to_ascii_lowercase().contains("host: absent.localhost:") => {
                                    r_count.fetch_add(1, Ordering::SeqCst);
                                    ("404 Not Found", "text/plain", String::new())
                                }
                                "/robots.txt" if second_origin => {
                                    r_count.fetch_add(1, Ordering::SeqCst);
                                    ("200 OK", "text/plain", "User-agent: *\nDisallow: /sites/*/other\n".to_owned())
                                }
                                "/sites/513/1" => (
                                    "200 OK", "text/html",
                                    format!("<html><body>{}</body></html>", (2..=513)
                                        .map(|page| format!(r#"<a href="/sites/513/{page}">{page}</a>"#))
                                        .collect::<String>()),
                                ),
                                leaf if leaf.starts_with("/sites/513/") => (
                                    "200 OK", "text/html", "<html>Leaf</html>".to_owned(),
                                ),
                                "/sites/11/1" => (
                                    "200 OK", "text/html",
                                    format!("<html><body>{}</body></html>", (1..=11)
                                        .map(|page| format!(r#"<a href="/sites/11/{page}">{page}</a>"#))
                                        .collect::<String>()),
                                ),
                                leaf if leaf.starts_with("/sites/11/") => (
                                    "200 OK", "text/html", "<html><body>Article</body></html>".to_owned(),
                                ),
                                "/sites/3/origins" => (
                                    "200 OK",
                                    "text/html",
                                    format!(r#"<html><body>
                                        <a href="/sites/3/private">blocked</a>
                                        <a href="http://two.localhost:{port}/sites/3/private">allowed</a>
                                        <a href="http://two.localhost:{port}/sites/3/other">blocked</a>
                                        <a href="http://two.localhost:{port}/sites/3/3">allowed</a>
                                    </body></html>"#),
                                ),
                                "/sites/3/private" if second_origin => (
                                    "200 OK", "text/html", "<html>Allowed</html>".to_owned(),
                                ),
                                "/robots.txt" => {
                                    r_count.fetch_add(1, Ordering::SeqCst);
                                    (
                                        "200 OK",
                                        "text/plain",
                                        "User-agent: *\nDisallow: /sites/*/private\nDisallow: /secret\n"
                                            .to_owned(),
                                    )
                                }
                                "/sites/3/private" | "/sites/3/other" | "/secret" => {
                                    d_count.fetch_add(1, Ordering::SeqCst);
                                    (
                                        "200 OK",
                                        "text/html",
                                        "<html><body>Private</body></html>".to_owned(),
                                    )
                                }
                                "/sites/3/1" => (
                                    "200 OK",
                                    "text/html",
                                    "<html><body><a href=\"/sites/3/2\">2</a><a href=\"/sites/3/private\">p</a><a href=\"/secret\">s</a></body></html>"
                                        .to_owned(),
                                ),
                                "/sites/3/2" => (
                                    "200 OK",
                                    "text/html",
                                    "<html><body><a href=\"/sites/3/3\">3</a><a href=\"/sites/3/private\">p</a></body></html>"
                                        .to_owned(),
                                ),
                                "/sites/3/3" => (
                                    "200 OK",
                                    "text/html",
                                    "<html><body>Done</body></html>".to_owned(),
                                ),
                                "/sites/3/redir-start" => (
                                    "200 OK",
                                    "text/html",
                                    "<html><body><a href=\"/sites/3/moved/2\">m</a></body></html>"
                                        .to_owned(),
                                ),
                                "/sites/3/broken" => ("503 Service Unavailable", "text/html", String::new()),
                                "/sites/3/drop" => continue,
                                "/sites/3/bad" => ("400 Bad Request", "text/plain", String::new()),
                                "/sites/3/moved/2" => {
                                    let response = "HTTP/1.1 301 Moved Permanently\r\nLocation: /sites/3/final-2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                                    let _ = stream.write_all(response.as_bytes());
                                    let _ = stream.flush();
                                    continue;
                                }
                                "/sites/3/final-2" => (
                                    "200 OK",
                                    "text/html",
                                    "<html><body>Redirected destination</body></html>".to_owned(),
                                ),
                                _ => ("404 Not Found", "text/plain", "not found".to_owned()),
                            };
                            let response = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });

            Self {
                port,
                robots_fetches,
                disallowed_fetches,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn subscribe_capacity_is_bounded_by_concurrency() {
        assert_eq!(subscribe_capacity(0), 16);
        assert_eq!(subscribe_capacity(1), 16);
        assert_eq!(subscribe_capacity(4), 16);
        assert_eq!(subscribe_capacity(8), 16);
        assert_eq!(subscribe_capacity(16), 32);
        assert_eq!(subscribe_capacity(32), 64);
        assert_eq!(subscribe_capacity(64), 128);
        assert_eq!(subscribe_capacity(200), 400);
        assert_eq!(subscribe_capacity(512), 512);
        assert_eq!(subscribe_capacity(u32::MAX), 512);
    }

    #[test]
    fn expand_robots_disallows_handles_wildcard_and_literal_rules() {
        let robots = "\
User-agent: OtherBot
Disallow: /ignored

User-agent: *
# comment
Disallow: /sites/*/private
Allow: /sites/*/private/visible$
Disallow: /corpus/private
";
        let rules = RobotsRules::parse(robots);
        assert!(!rules.allows("/sites/5/private"));
        assert!(!rules.allows("/sites/9/private/nested"));
        assert!(!rules.allows("/corpus/private"));
        assert!(rules.allows("/ignored"));
        assert!(rules.allows("/sites/9/private/visible"));
        assert!(!rules.allows("/sites/9/private/visible/extra"));
    }

    #[test]
    fn chrome_bin_version_parity_enforced() {
        let dir =
            std::env::temp_dir().join(format!("gf-spider-chrome-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let fake_bin = dir.join("chrome");
        std::fs::write(
            &fake_bin,
            "#!/bin/sh\necho 'Google Chrome for Testing 156.0.8078.4'\n",
        )
        .expect("write stub");
        let mut perms = std::fs::metadata(&fake_bin)
            .expect("metadata")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bin, perms).expect("chmod");
        let bin_str = fake_bin.to_string_lossy().into_owned();

        let ok_full = resolve_canonical_chrome_with(
            Some(&bin_str),
            Some("Google Chrome for Testing 156.0.8078.4"),
        )
        .expect("full version match");
        assert_eq!(ok_full.numeric_version.as_deref(), Some("156.0.8078.4"));

        let ok_num = resolve_canonical_chrome_with(Some(&bin_str), Some("156.0.8078.4"))
            .expect("numeric version match");
        assert_eq!(ok_num.numeric_version.as_deref(), Some("156.0.8078.4"));

        let err_mismatch = resolve_canonical_chrome_with(
            Some(&bin_str),
            Some("Google Chrome for Testing 155.0.0.1"),
        )
        .expect_err("version mismatch must fail closed");
        assert!(
            err_mismatch.contains("CHROME_BIN version mismatch"),
            "{err_mismatch}"
        );

        let missing = dir.join("missing-chrome");
        let err_missing = resolve_canonical_chrome_with(Some(&missing.to_string_lossy()), None)
            .expect_err("missing CHROME_BIN must fail closed");
        assert!(
            err_missing.contains("injected CHROME_BIN does not exist"),
            "{err_missing}"
        );

        let err_unset = resolve_canonical_chrome_with(None, None)
            .expect_err("unset CHROME_BIN must fail closed");
        assert!(
            err_unset.contains("no canonical Chromium binary available"),
            "{err_unset}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn respect_robots_fetches_robots_txt_at_most_once_and_blocks_disallows() {
        let server = TestServer::start();
        let spec = TrialSpec {
            scenario: "raw".to_owned(),
            seed_url: format!("http://127.0.0.1:{}/sites/3/1", server.port),
            proving_ground_addr: SocketAddr::from(([127, 0, 0, 1], server.port)),
            expected_pages: 3,
            concurrency: 4,
            timeout: Duration::from_secs(5),
            respect_robots: true,
            render_js: false,
            expected_chrome_version: None,
        };
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], Value::Bool(true), "unexpected output: {out}");
        assert_eq!(out["pages_fetched"], json!(3), "unexpected output: {out}");
        assert_eq!(
            out["http_client"],
            json!({
                "page_attempts": 3,
                "budget_rejections": null,
                "settings": {
                    "worker_limit": 4,
                    "page_budget": 3,
                    "request_timeout_ms": 5000,
                    "retry_limit": 0,
                    "transport_retry_limit": null,
                    "client_scope": "job",
                    "policy_scope": "job",
                    "document_cache": "bypassed",
                },
            })
        );
        assert!(out["delivery_timing"]["first_result_ms"].is_number());
        assert!(out["delivery_timing"]["last_consumed_ms"].is_number());
        assert!(out["delivery_timing"]["close_completed_ms"].is_number());
        assert_eq!(
            server.robots_fetches.load(Ordering::SeqCst),
            1,
            "Spider must fetch /robots.txt at most once per host per trial",
        );
        assert_eq!(
            server.disallowed_fetches.load(Ordering::SeqCst),
            0,
            "Spider must not fetch disallowed paths",
        );
    }

    #[tokio::test]
    async fn polite_discovers_origins_and_fetches_distinct_rules_for_each() {
        let server = TestServer::start();
        let spec = TrialSpec {
            scenario: "polite".to_owned(),
            seed_url: format!("http://one.localhost:{}/sites/3/origins", server.port),
            proving_ground_addr: SocketAddr::from(([127, 0, 0, 1], server.port)),
            expected_pages: 3,
            concurrency: 4,
            timeout: Duration::from_secs(5),
            respect_robots: true,
            render_js: false,
            expected_chrome_version: None,
        };
        let out = run_spider_trial(&spec).await;
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 2, "{out}");
        assert_eq!(server.disallowed_fetches.load(Ordering::SeqCst), 0);
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["pages_fetched"], json!(3), "{out}");
        assert!(
            out["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["url"]
                    == format!("http://two.localhost:{}/sites/3/private", server.port))
        );
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn routes_both_robots_and_pages_to_the_proving_ground_address() {
        let server = TestServer::listen("127.0.0.2:0");
        let spec = TrialSpec::from_value(&json!({
            "scenario":"polite", "expected_pages":3, "respect_robots":true,
            "seed_url":format!("http://one.localhost:{}/sites/3/origins", server.port),
            "proving_ground_addr":format!("127.0.0.2:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 2);
        assert_eq!(server.disallowed_fetches.load(Ordering::SeqCst), 0);
    }

    impl TestServer {
        async fn one_page(&self, scenario: &str, respect: bool, host: &str, path: &str) -> Value {
            let spec = TrialSpec::from_value(&json!({
                "scenario": scenario, "respect_robots": respect, "expected_pages": 1,
                "seed_url": format!("http://{host}:{}{path}", self.port),
                "proving_ground_addr": format!("127.0.0.1:{}", self.port),
            }))
            .unwrap();
            run_spider_trial(&spec).await
        }
    }

    fn assert_no_delivery(out: &Value) {
        assert_eq!(out["ok"], false, "{out}");
        assert!(out["error"].is_string(), "{out}");
        assert_eq!(out["pages_fetched"], 0);
        assert_eq!(out["items"], json!([]));
    }

    async fn assert_policy_blocks_page(host: &str) {
        let server = TestServer::start();
        let out = server.one_page("polite", true, host, "/secret").await;
        assert_no_delivery(&out);
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(server.disallowed_fetches.load(Ordering::SeqCst), 0);
        assert_eq!(out["http_client"]["page_attempts"], 0);
    }

    #[tokio::test]
    async fn robots_429_blocks_the_page_without_retry() {
        assert_policy_blocks_page("busy.localhost").await;
    }

    #[tokio::test]
    async fn robots_503_blocks_the_page_without_retry() {
        assert_policy_blocks_page("down.localhost").await;
    }

    #[tokio::test]
    async fn robots_404_allows_the_page_without_retry() {
        let server = TestServer::start();
        let out = server
            .one_page("polite", true, "absent.localhost", "/secret")
            .await;
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(server.disallowed_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(out["http_client"]["page_attempts"], 1);
        assert_eq!(out["pages_fetched"], 1);
        assert_eq!(out["items"][0]["status"], 200);
    }

    fn assert_bad_request_delivered(out: &Value) {
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["pages_fetched"], 1);
        let items = out["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["status"], 400);
    }

    #[tokio::test]
    async fn raw_bad_request_delivers_the_http_response() {
        let server = TestServer::start();
        let out = server
            .one_page("raw", false, "one.localhost", "/sites/3/bad")
            .await;
        assert_bad_request_delivered(&out);
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn raw_dropped_connection_delivers_no_response() {
        let server = TestServer::start();
        let out = server
            .one_page("raw", false, "one.localhost", "/sites/3/drop")
            .await;
        assert_no_delivery(&out);
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn polite_bad_request_delivers_the_http_response() {
        let server = TestServer::start();
        let out = server
            .one_page("polite", true, "one.localhost", "/sites/3/bad")
            .await;
        assert_bad_request_delivered(&out);
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn polite_dropped_connection_delivers_no_response() {
        let server = TestServer::start();
        let out = server
            .one_page("polite", true, "one.localhost", "/sites/3/drop")
            .await;
        assert_no_delivery(&out);
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn native_crawl_reports_each_page_when_a_burst_exceeds_the_delivery_queue() {
        let server = TestServer::start();
        let base = format!("http://one.localhost:{}/sites/513", server.port);
        let spec = TrialSpec::from_value(&json!({
            "scenario": "raw", "expected_pages": 513, "concurrency": 200,
            "seed_url": format!("{base}/1"),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(true), "{}", out["error"]);
        assert_eq!(out["pages_fetched"], json!(513));
        let items = out["items"].as_array().unwrap();
        let urls = items
            .iter()
            .map(|item| item["url"].as_str().unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(urls.len(), 513);
        assert!(urls.contains(spec.seed_url.as_str()));
        assert!(items.iter().all(|item| item["status"] == 200));
        assert_eq!(items.iter().filter(|item| item["bytes"] == 17).count(), 512);
    }

    #[tokio::test]
    async fn serial_handled_crawl_consumes_every_link_on_a_wide_page() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "handled", "expected_pages": 11, "concurrency": 1,
            "seed_url": format!("http://article.localhost:{}/sites/11/1", server.port),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["pages_fetched"], json!(11), "{}", out["error"]);
        assert_eq!(out["handler_calls"], json!(11));
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 0);
        let urls = out["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["url"].as_str().unwrap())
            .collect::<HashSet<_>>();
        assert_eq!(urls.len(), 11);
    }

    #[tokio::test]
    async fn scheduled_pages_wait_for_a_busy_handler_without_dropping_results() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "handled", "expected_pages": 11, "concurrency": 4,
            "seed_url": format!("http://article.localhost:{}/sites/11/1", server.port),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let mut website = Website::new(&spec.seed_url);
        let client =
            build_local_redirect_client(&mut website, &spec.seed_url, spec.proving_ground_addr)
                .unwrap();
        let (sender, mut pages) = tokio::sync::mpsc::channel::<Page>(1);
        let consume = async {
            let mut urls = HashSet::new();
            while let Some(page) = pages.recv().await {
                urls.insert(page.get_url_final().to_owned());
            }
            urls
        };
        let attempts = Arc::default();
        let (result, urls) = tokio::join!(crawl_pages(&spec, sender, client, &attempts), consume);
        result.unwrap();
        assert_eq!(urls.len(), 11);
    }

    #[tokio::test]
    async fn handled_bad_request_calls_the_handler_without_fields() {
        let server = TestServer::start();
        let out = server
            .one_page("handled", false, "127.0.0.1", "/sites/3/bad")
            .await;
        assert_bad_request_delivered(&out);
        assert_eq!(out["handler_calls"], 1);
        assert!(out["items"][0].get("fields").is_none());
    }

    #[tokio::test]
    async fn handled_server_error_calls_the_handler_without_delivery() {
        let server = TestServer::start();
        let out = server
            .one_page("handled", false, "127.0.0.1", "/sites/3/broken")
            .await;
        assert_no_delivery(&out);
        assert_eq!(out["handler_calls"], 1);
    }

    #[tokio::test]
    async fn handled_dropped_connection_never_calls_the_handler() {
        let server = TestServer::start();
        let out = server
            .one_page("handled", false, "127.0.0.1", "/sites/3/drop")
            .await;
        assert_no_delivery(&out);
        assert_eq!(out["handler_calls"], 0);
    }

    #[tokio::test]
    async fn handled_trial_counts_materialized_handlers_and_reports_their_delivery() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "handled", "expected_pages": 1,
            "seed_url": format!("http://127.0.0.1:{}/sites/3/3", server.port),
            "proving_ground_addr":format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(true), "{out}");
        assert_eq!(out["handler_calls"], json!(1));
        assert_eq!(out["items"][0]["fields"].as_object().unwrap().len(), 20);
        assert_eq!(
            out["delivery_timing"]["first_result_ms"],
            out["delivery_timing"]["last_consumed_ms"]
        );
    }

    #[tokio::test]
    async fn policy_failure_prevents_page_admission() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "polite", "respect_robots": true,
            "seed_url": format!("http://busy.localhost:{}/secret", server.port),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(false), "{out}");
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
        assert_eq!(out["http_client"]["page_attempts"], json!(0));
    }

    #[tokio::test]
    async fn handled_dispatch_counts_a_dropped_connection_before_delivery() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "handled", "concurrency": 1,
            "seed_url": format!("http://one.localhost:{}/sites/3/drop", server.port),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(false), "{out}");
        assert_eq!(out["handler_calls"], json!(0));
        assert_eq!(out["http_client"]["page_attempts"], json!(1));
        assert_eq!(out["http_client"]["settings"]["worker_limit"], json!(1));
    }

    #[tokio::test]
    async fn website_discloses_its_budget_without_deriving_attempts_from_delivery() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "raw", "expected_pages": 4_294_967_296_u64,
            "seed_url": format!("http://127.0.0.1:{}/sites/3/3", server.port),
            "proving_ground_addr": format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["pages_fetched"], json!(1));
        let client = &out["http_client"];
        assert_eq!(client.get("page_attempts"), Some(&Value::Null));
        assert_eq!(client["settings"]["page_budget"], json!(u32::MAX));
        assert_eq!(client["settings"]["policy_scope"], json!("disabled"));
    }

    #[tokio::test]
    async fn invalid_http_seed_cannot_claim_applied_client_controls() {
        let spec = TrialSpec::from_value(&json!({
            "scenario": "raw", "seed_url": "invalid",
            "proving_ground_addr": "127.0.0.1:1234",
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(false));
        assert_eq!(out["http_client"]["page_attempts"], json!(0));
        assert_eq!(
            out["http_client"]["settings"].get("worker_limit"),
            Some(&Value::Null)
        );
    }

    #[tokio::test]
    async fn server_error_does_not_count_as_a_delivered_page() {
        let server = TestServer::start();
        let spec = TrialSpec::from_value(&json!({
            "scenario": "raw", "expected_pages": 1,
            "seed_url": format!("http://127.0.0.1:{}/sites/3/broken", server.port),
            "proving_ground_addr":format!("127.0.0.1:{}", server.port),
        }))
        .unwrap();
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], json!(false), "{out}");
        assert_eq!(out["pages_fetched"], json!(0));
    }

    #[tokio::test]
    async fn fetch_robots_disallows_resolves_localhost_subdomains_to_loopback() {
        let server = TestServer::start();
        let seed_url = format!("http://polite-1.localhost:{}/sites/3/1", server.port);
        let mut website = Website::new(&seed_url);
        let client = build_local_redirect_client(
            &mut website,
            &seed_url,
            SocketAddr::from(([127, 0, 0, 1], server.port)),
        )
        .unwrap();
        website.set_http_client(client);
        let (client, _control) = website.setup_base();
        let rules = fetch_robots_disallows(&client, &Url::parse(&seed_url).unwrap())
            .await
            .unwrap();
        assert_eq!(server.robots_fetches.load(Ordering::SeqCst), 1);
        assert!(!rules.allows("/sites/3/private"));
        assert!(!rules.allows("/sites/9/private"));
        assert!(rules.allows("/sites/3/1"));
    }

    #[tokio::test]
    async fn local_proving_ground_301_redirect_is_followed() {
        let server = TestServer::start();
        let spec = TrialSpec {
            scenario: "realistic".to_owned(),
            seed_url: format!("http://127.0.0.1:{}/sites/3/redir-start", server.port),
            proving_ground_addr: SocketAddr::from(([127, 0, 0, 1], server.port)),
            expected_pages: 2,
            concurrency: 4,
            timeout: Duration::from_secs(5),
            respect_robots: false,
            render_js: false,
            expected_chrome_version: None,
        };
        let out = run_spider_trial(&spec).await;
        assert_eq!(out["ok"], Value::Bool(true), "unexpected output: {out}");
        assert_eq!(out["pages_fetched"], json!(2), "unexpected output: {out}");
        assert!(
            out["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["url"]
                    == format!("http://127.0.0.1:{}/sites/3/final-2", server.port)),
            "{out}"
        );
    }

    #[test]
    fn extract_handled_fields_reads_all_twenty_article_fields() {
        let html = br#"<!doctype html>
<html>
<head><title>  Oak Bench &amp; Co.  </title></head>
<body>
<header><p>Tidewater Supply masthead</p></header>
<nav>
<p>Catalogue index navigation</p>
<a href="/sites/5/1">Home</a>
<ul class="pages">
<li><a href="/sites/5/2">Pine Table</a></li>
<li><a href="/sites/5/3">Cedar Stool</a></li>
</ul>
</nav>
<main>
<article class="item" data-id="S-0000001">
<h1 class="name">Oak Bench</h1>
<p>First paragraph.</p>
<div class="ad-slot"><p>Sponsored offer</p></div>
<p>Second paragraph.</p>
<p>Third paragraph.</p>
<p>Fourth.</p><p>Fifth.</p><p>Sixth.</p><p>Seventh.</p><p>Eighth.</p>
</article>
</main>
<footer><p>Tidewater Supply imprint and terms</p></footer>
</body>
</html>"#;
        let fields = extract_handled_fields(html, "http://article.localhost/sites/5/1")
            .expect("extract 20 handled fields");
        assert_eq!(fields.len(), 20);
        assert_eq!(fields["title"], json!("Oak Bench & Co."));
        assert_eq!(fields["name"], json!("Oak Bench"));
        assert_eq!(fields["id"], json!("S-0000001"));
        assert_eq!(fields["home"], json!("/sites/5/1"));
        assert_eq!(fields["home_label"], json!("Home"));
        assert_eq!(fields["header"], json!("Tidewater Supply masthead"));
        assert_eq!(fields["nav"], json!("Catalogue index navigation"));
        assert_eq!(
            fields["footer"],
            json!("Tidewater Supply imprint and terms")
        );
        assert_eq!(fields["first_child"], json!("/sites/5/2"));
        assert_eq!(fields["first_child_name"], json!("Pine Table"));
        assert_eq!(fields["second_child"], json!("/sites/5/3"));
        assert_eq!(fields["second_child_name"], json!("Cedar Stool"));
        assert_eq!(fields["paragraph_1"], json!("First paragraph."));
        assert_eq!(fields["paragraph_2"], json!("Second paragraph."));
        assert_eq!(fields["paragraph_3"], json!("Third paragraph."));
        assert_eq!(fields["paragraph_4"], json!("Fourth."));
        assert_eq!(fields["paragraph_5"], json!("Fifth."));
        assert_eq!(fields["paragraph_6"], json!("Sixth."));
        assert_eq!(fields["paragraph_7"], json!("Seventh."));
        assert_eq!(fields["paragraph_8"], json!("Eighth."));
    }

    #[test]
    fn extract_handled_fields_returns_null_for_missing_html_attributes() {
        let html = br#"<!doctype html>
<html>
<head><title>Missing Attrs</title></head>
<body>
<nav><a>Home without href</a></nav>
<main>
<article class="item">
<h1 class="name">No ID Item</h1>
</article>
</main>
</body>
</html>"#;
        let fields = extract_handled_fields(html, "http://article.localhost/sites/1/1")
            .expect("extract handled fields with missing attributes");
        assert_eq!(fields["paragraph_4"], Value::Null);
        assert_eq!(fields["paragraph_8"], Value::Null);
        assert_eq!(
            fields["id"],
            Value::Null,
            "missing data-id attribute must serialize as null, not empty string"
        );
        assert_eq!(
            fields["home"],
            Value::Null,
            "missing href attribute must serialize as null, not empty string"
        );
        assert_eq!(fields["home_label"], json!("Home without href"));
        assert_eq!(
            extract_rendered_viewport(
                br#"<ul class="pages" data-rendered-viewport="1440x900"></ul>"#
            ),
            Some((1440, 900))
        );
        assert_eq!(
            extract_rendered_viewport(br#"<ul class="pages"></ul>"#),
            None
        );
    }

    fn pack_u16_pair(hi: u16, lo: u16) -> u32 {
        (u32::from(hi) << 16) | u32::from(lo)
    }

    fn write_vs_version_info_block(dst: &mut [u8], value_len: u16, ver: (u16, u16, u16, u16)) {
        dst[0..2].copy_from_slice(&(PE_VS_VERSION_MIN_BYTES as u16).to_le_bytes());
        dst[2..4].copy_from_slice(&value_len.to_le_bytes());
        dst[6..38].copy_from_slice(&PE_VS_KEY_UTF16LE);
        dst[40..44].copy_from_slice(&0xFEEF_04BDu32.to_le_bytes());
        dst[44..48].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        let ms = pack_u16_pair(ver.0, ver.1);
        let ls = pack_u16_pair(ver.2, ver.3);
        dst[48..52].copy_from_slice(&ms.to_le_bytes());
        dst[52..56].copy_from_slice(&ls.to_le_bytes());
        dst[56..60].copy_from_slice(&ms.to_le_bytes());
        dst[60..64].copy_from_slice(&ls.to_le_bytes());
    }

    fn build_spider_pe64(
        rsrc_size: usize,
        rsrc_off: usize,
        rsrc_rva: u32,
        fill_rsrc: impl FnOnce(&mut [u8]),
    ) -> Vec<u8> {
        let pe_off: usize = 0x80;
        let coff_off = pe_off + 4;
        let opt_off = coff_off + 20;
        let opt_size: usize = 240;
        let sec_off = opt_off + opt_size;
        let mut buf = vec![0u8; rsrc_off + rsrc_size];
        buf[0..2].copy_from_slice(b"MZ");
        buf[0x3C..0x40].copy_from_slice(&(pe_off as u32).to_le_bytes());
        buf[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        buf[coff_off..coff_off + 2].copy_from_slice(&0x8664u16.to_le_bytes());
        buf[coff_off + 2..coff_off + 4].copy_from_slice(&1u16.to_le_bytes());
        buf[coff_off + 16..coff_off + 18].copy_from_slice(&(opt_size as u16).to_le_bytes());
        buf[opt_off..opt_off + 2].copy_from_slice(&0x020Bu16.to_le_bytes());
        buf[opt_off + 108..opt_off + 112].copy_from_slice(&16u32.to_le_bytes());
        buf[opt_off + 128..opt_off + 132].copy_from_slice(&rsrc_rva.to_le_bytes());
        buf[opt_off + 132..opt_off + 136].copy_from_slice(&(rsrc_size as u32).to_le_bytes());
        buf[sec_off..sec_off + 5].copy_from_slice(b".rsrc");
        buf[sec_off + 8..sec_off + 12].copy_from_slice(&(rsrc_size as u32).to_le_bytes());
        buf[sec_off + 12..sec_off + 16].copy_from_slice(&rsrc_rva.to_le_bytes());
        buf[sec_off + 16..sec_off + 20].copy_from_slice(&(rsrc_size as u32).to_le_bytes());
        buf[sec_off + 20..sec_off + 24].copy_from_slice(&(rsrc_off as u32).to_le_bytes());
        fill_rsrc(&mut buf[rsrc_off..]);
        buf
    }

    #[test]
    fn resolve_canonical_chrome_reads_pe_version_without_spawning() {
        let dir =
            std::env::temp_dir().join(format!("goodfetch-spider-pe-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir temp dir");

        let rsrc_rva: u32 = 0x2000;
        let decoy_rel: usize = 0xA0;
        let real_rel: usize = 0x120;
        let rsrc_size = real_rel + PE_VS_VERSION_MIN_BYTES;
        let buf = build_spider_pe64(rsrc_size, 0x400, rsrc_rva, |rsrc| {
            // Level 1 (RT_VERSION=16 -> +0x40) -> Level 2 (ID=1 -> +0x60) -> Level 3 (0x0409 -> +0x80).
            rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[16..20].copy_from_slice(&PE_RT_VERSION.to_le_bytes());
            rsrc[20..24].copy_from_slice(&(PE_SUBDIR_FLAG | 0x40).to_le_bytes());

            rsrc[0x40 + 14..0x40 + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[0x40 + 16..0x40 + 20].copy_from_slice(&1u32.to_le_bytes());
            rsrc[0x40 + 20..0x40 + 24].copy_from_slice(&(PE_SUBDIR_FLAG | 0x60).to_le_bytes());

            rsrc[0x60 + 14..0x60 + 16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[0x60 + 16..0x60 + 20].copy_from_slice(&0x0409u32.to_le_bytes());
            rsrc[0x60 + 20..0x60 + 24].copy_from_slice(&0x80u32.to_le_bytes());

            rsrc[0x80..0x84].copy_from_slice(&(rsrc_rva + real_rel as u32).to_le_bytes());
            rsrc[0x84..0x88].copy_from_slice(&(PE_VS_VERSION_MIN_BYTES as u32).to_le_bytes());

            // Unreferenced decoy before the real RT_VERSION leaf must be ignored.
            write_vs_version_info_block(
                &mut rsrc[decoy_rel..decoy_rel + PE_VS_VERSION_MIN_BYTES],
                52,
                (99, 9, 9, 9),
            );
            write_vs_version_info_block(
                &mut rsrc[real_rel..real_rel + PE_VS_VERSION_MIN_BYTES],
                52,
                (159, 0, 8154, 6),
            );
        });

        let fake_exe = dir.join("chrome.exe");
        std::fs::write(&fake_exe, buf).expect("write fake pe");
        let fake_str = fake_exe.to_str().expect("utf8");
        let info = resolve_canonical_chrome_with(Some(fake_str), Some("159.0.8154.6"))
            .expect("PE version probe must succeed without spawning");
        assert_eq!(info.version_string, "159.0.8154.6");
        assert_eq!(info.numeric_version.as_deref(), Some("159.0.8154.6"));

        // Bare PE version also matches a product-prefixed GOODFETCH_EXPECTED_CHROME_VERSION,
        // while prefixed-vs-prefixed product mismatches remain rejected.
        resolve_canonical_chrome_with(
            Some(fake_str),
            Some("Google Chrome for Testing 159.0.8154.6"),
        )
        .expect("bare PE version matches product-prefixed expected pin");
        let prefixed_actual = ChromeBinaryInfo {
            executable_path: fake_str.to_owned(),
            version_string: "Google Chrome for Testing 159.0.8154.6".to_owned(),
            numeric_version: Some("159.0.8154.6".to_owned()),
        };
        assert!(
            assert_chrome_version_matches(&prefixed_actual, "Chromium 159.0.8154.6").is_err(),
            "different product prefix on prefixed actual must still fail closed"
        );

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("chrome.exe")]);

        // Truncated wValueLength (< 52) must fail closed.
        let short_val =
            build_spider_pe64(0xA0 + PE_VS_VERSION_MIN_BYTES, 0x400, rsrc_rva, |rsrc| {
                rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[16..20].copy_from_slice(&PE_RT_VERSION.to_le_bytes());
                rsrc[20..24].copy_from_slice(&(PE_SUBDIR_FLAG | 0x40).to_le_bytes());
                rsrc[0x40 + 14..0x40 + 16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[0x40 + 16..0x40 + 20].copy_from_slice(&1u32.to_le_bytes());
                rsrc[0x40 + 20..0x40 + 24].copy_from_slice(&(PE_SUBDIR_FLAG | 0x60).to_le_bytes());
                rsrc[0x60 + 14..0x60 + 16].copy_from_slice(&1u16.to_le_bytes());
                rsrc[0x60 + 16..0x60 + 20].copy_from_slice(&0x0409u32.to_le_bytes());
                rsrc[0x60 + 20..0x60 + 24].copy_from_slice(&0x80u32.to_le_bytes());
                rsrc[0x80..0x84].copy_from_slice(&(rsrc_rva + 0xA0).to_le_bytes());
                rsrc[0x84..0x88].copy_from_slice(&(PE_VS_VERSION_MIN_BYTES as u32).to_le_bytes());
                write_vs_version_info_block(
                    &mut rsrc[0xA0..0xA0 + PE_VS_VERSION_MIN_BYTES],
                    51,
                    (159, 0, 8154, 6),
                );
            });
        let short_exe = dir.join("short.exe");
        std::fs::write(&short_exe, short_val).expect("write short pe");
        assert_eq!(read_pe_version_from_rsrc(&short_exe), None);

        // Self-aliasing 4096x4096 PE resource bomb must fail closed in milliseconds.
        let n = PE_MAX_DIR_ENTRIES;
        let l2_rel = 0x40usize;
        let dir_bytes = 16 + n * 8;
        let l3_rel = l2_rel + dir_bytes;
        let de_rel = l3_rel + dir_bytes;
        let vi_rel = de_rel + 16;
        let bomb = build_spider_pe64(vi_rel + PE_VS_VERSION_MIN_BYTES, 0x400, rsrc_rva, |rsrc| {
            rsrc[14..16].copy_from_slice(&1u16.to_le_bytes());
            rsrc[16..20].copy_from_slice(&PE_RT_VERSION.to_le_bytes());
            rsrc[20..24].copy_from_slice(&(PE_SUBDIR_FLAG | l2_rel as u32).to_le_bytes());

            rsrc[l2_rel + 14..l2_rel + 16].copy_from_slice(&(n as u16).to_le_bytes());
            let l3_ptr = PE_SUBDIR_FLAG | l3_rel as u32;
            for i in 0..n {
                let off = l2_rel + 16 + i * 8;
                rsrc[off..off + 4].copy_from_slice(&((i + 1) as u32).to_le_bytes());
                rsrc[off + 4..off + 8].copy_from_slice(&l3_ptr.to_le_bytes());
            }

            rsrc[l3_rel + 14..l3_rel + 16].copy_from_slice(&(n as u16).to_le_bytes());
            for i in 0..n {
                let off = l3_rel + 16 + i * 8;
                rsrc[off..off + 4].copy_from_slice(&((i + 1) as u32).to_le_bytes());
                rsrc[off + 4..off + 8].copy_from_slice(&(de_rel as u32).to_le_bytes());
            }

            rsrc[de_rel..de_rel + 4].copy_from_slice(&(rsrc_rva + vi_rel as u32).to_le_bytes());
            rsrc[de_rel + 4..de_rel + 8]
                .copy_from_slice(&(PE_VS_VERSION_MIN_BYTES as u32).to_le_bytes());
            write_vs_version_info_block(
                &mut rsrc[vi_rel..vi_rel + PE_VS_VERSION_MIN_BYTES],
                52,
                (0, 0, 0, 0),
            );
        });
        let bomb_exe = dir.join("bomb.exe");
        std::fs::write(&bomb_exe, bomb).expect("write bomb pe");
        let started = Instant::now();
        assert_eq!(read_pe_version_from_rsrc(&bomb_exe), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "4096x4096 self-aliasing PE bomb must fail closed within 1s"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
