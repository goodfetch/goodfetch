// Cross-platform Rust competitor adapter scaffold (spec #4144, ticket #4172).
// Pure stdlib HTTP/1.1 implementation so `cargo build --offline` works on Linux,
// macOS, and Windows with zero external crate downloads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Spec {
    seed_url: String,
    pg_addr: String,
    expected_pages: u64,
    respect_robots: bool,
    timeout_ms: u64,
}

struct Item {
    url: String,
    status: u16,
    bytes: usize,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--warm") {
        let ready = format!(
            "{{\"type\":\"ready\",\"protocol\":1,\"pid\":{}}}",
            std::process::id()
        );
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{ready}");
        let _ = out.flush();
        drop(out);

        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(raw) = line else { break };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains("\"type\":\"quit\"") || trimmed.contains("\"type\": \"quit\"") {
                break;
            }
            let id = extract_json_string(trimmed, "id").unwrap_or_else(|| "unknown".to_owned());
            let spec = parse_spec(trimmed);
            let result_json = run_trial_json(&spec);
            let mut out = std::io::stdout().lock();
            let _ = writeln!(
                out,
                "{{\"type\":\"done\",\"id\":\"{}\",\"result\":{result_json}}}",
                escape_json(&id)
            );
            let _ = out.flush();
        }
        return;
    }

    let spec_path = arg_value(&args, "--spec").map(PathBuf::from);
    let out_path = arg_value(&args, "--out").map(PathBuf::from);
    let (Some(spec_path), Some(out_path)) = (spec_path, out_path) else {
        eprintln!("usage: scaffold-rust --spec <spec.json> --out <out.json> | --warm");
        std::process::exit(2);
    };
    let raw = std::fs::read_to_string(&spec_path).unwrap_or_else(|e| {
        eprintln!("failed reading spec: {e}");
        std::process::exit(1);
    });
    let spec = parse_spec(&raw);
    let json = run_trial_json(&spec);
    if let Err(e) = std::fs::write(&out_path, json) {
        eprintln!("failed writing output: {e}");
        std::process::exit(1);
    }
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn parse_spec(json: &str) -> Spec {
    Spec {
        seed_url: extract_json_string(json, "seed_url").unwrap_or_default(),
        pg_addr: extract_json_string(json, "proving_ground_addr").unwrap_or_default(),
        expected_pages: extract_json_u64(json, "expected_pages").unwrap_or(1).max(1),
        respect_robots: extract_json_bool(json, "respect_robots").unwrap_or(false),
        timeout_ms: extract_json_u64(json, "timeout_ms").unwrap_or(30_000).max(1_000),
    }
}

fn run_trial_json(spec: &Spec) -> String {
    let started = Instant::now();
    let timeout = Duration::from_millis(spec.timeout_ms);
    let mut queue = VecDeque::new();
    queue.push_back(spec.seed_url.clone());
    let mut visited = BTreeSet::new();
    let mut robots_cache: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut items: Vec<Item> = Vec::new();

    while let Some(url) = queue.pop_front() {
        if items.len() as u64 >= spec.expected_pages {
            break;
        }
        if !visited.insert(url.clone()) {
            continue;
        }
        let Some((scheme, authority, path)) = split_url(&url) else {
            continue;
        };
        if spec.respect_robots {
            if !robots_cache.contains_key(&authority) {
                let rules = match http_get(&spec.pg_addr, &authority, "/robots.txt", timeout) {
                    Ok((200, body)) => parse_disallow_rules(&body),
                    _ => Vec::new(),
                };
                robots_cache.insert(authority.clone(), rules);
            }
            if let Some(rules) = robots_cache.get(&authority)
                && is_disallowed(&path, rules)
            {
                continue;
            }
        }
        if let Ok((status, body)) = http_get(&spec.pg_addr, &authority, &path, timeout)
            && status == 200
        {
            let bytes = body.len();
            for next in extract_links(&body, &scheme, &authority, &path) {
                if !visited.contains(&next) {
                    queue.push_back(next);
                }
            }
            items.push(Item { url, status, bytes });
        }
    }

    let ok = items.len() as u64 >= spec.expected_pages;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let error_field = if ok {
        "null".to_owned()
    } else {
        format!(
            "\"fetched {}/{} pages\"",
            items.len(),
            spec.expected_pages
        )
    };
    let items_json: Vec<String> = items
        .iter()
        .map(|i| {
            format!(
                "{{\"url\":\"{}\",\"status\":{},\"bytes\":{}}}",
                escape_json(&i.url),
                i.status,
                i.bytes
            )
        })
        .collect();
    format!(
        "{{\"ok\":{ok},\"error\":{error_field},\"pages_fetched\":{},\"items\":[{}],\"browser_launched\":false,\"elapsed_ms\":{elapsed_ms:.3}}}",
        items.len(),
        items_json.join(",")
    )
}

fn split_url(url: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    Some((scheme.to_owned(), authority.to_owned(), path.to_owned()))
}

fn http_get(pg_addr: &str, host_header: &str, path: &str, timeout: Duration) -> Result<(u16, String), std::io::Error> {
    let mut stream = TcpStream::connect(pg_addr)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    let mut chunked = false;
    loop {
        let mut header = String::new();
        let n = reader.read_line(&mut header)?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if header.to_ascii_lowercase().starts_with("transfer-encoding:")
            && header.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let body_bytes = if chunked {
        read_chunked(&mut reader)?
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf)?;
        buf
    };
    Ok((status, String::from_utf8_lossy(&body_bytes).into_owned()))
}

fn read_chunked<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        if reader.read_line(&mut size_line)? == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("0");
        let len = usize::from_str_radix(hex, 16).unwrap_or(0);
        if len == 0 {
            break;
        }
        let mut chunk = vec![0u8; len];
        reader.read_exact(&mut chunk)?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}

fn parse_disallow_rules(robots_txt: &str) -> Vec<String> {
    let mut rules = Vec::new();
    let mut applies = false;
    for raw in robots_txt.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("user-agent:") {
            let agent = line.split_once(':').map_or("", |(_, v)| v.trim());
            applies = agent == "*";
        } else if applies && lower.starts_with("disallow:") {
            let pattern = line.split_once(':').map_or("", |(_, v)| v.trim());
            if !pattern.is_empty() {
                rules.push(pattern.to_owned());
            }
        }
    }
    rules
}

fn is_disallowed(path: &str, rules: &[String]) -> bool {
    for rule in rules {
        if let Some((prefix, suffix)) = rule.split_once('*') {
            if path.starts_with(prefix) && path[prefix.len()..].contains(suffix) {
                return true;
            }
        } else if path.starts_with(rule.as_str()) {
            return true;
        }
    }
    false
}

fn extract_links(html: &str, scheme: &str, authority: &str, current_path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = html;
    while let Some(idx) = rest.find("href=") {
        rest = &rest[idx + 5..];
        let Some(quote) = rest.chars().next() else {
            break;
        };
        if quote != '"' && quote != '\'' {
            continue;
        }
        rest = &rest[1..];
        let Some(end) = rest.find(quote) else {
            break;
        };
        let href = &rest[..end];
        rest = &rest[end + 1..];
        if href.starts_with("http://") || href.starts_with("https://") {
            out.push(href.to_owned());
        } else if href.starts_with('/') {
            out.push(format!("{scheme}://{authority}{href}"));
        } else if !href.is_empty() && !href.starts_with('#') {
            let dir = current_path.rsplit_once('/').map_or("", |(d, _)| d);
            out.push(format!("{scheme}://{authority}{dir}/{href}"));
        }
    }
    out
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(esc) = chars.next() {
                    match esc {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        other => out.push(other),
                    }
                }
            }
            '"' => return Some(out),
            other => out.push(other),
        }
    }
    None
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let digits: String = rest[colon + 1..]
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let val = rest[colon + 1..].trim_start();
    if val.starts_with("true") {
        Some(true)
    } else if val.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}
